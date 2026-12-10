//! Download for saved meetings: Markdown, plain text, or the kept audio as a
//! WAV file, written to the user's Downloads folder.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use phorminx_persistence::{FinalTranscriptState, Persistence, RetentionPolicy};

use crate::meeting_recording;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    Markdown,
    Text,
    Audio,
}

impl ExportFormat {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "markdown" => Some(Self::Markdown),
            "text" => Some(Self::Text),
            "audio" => Some(Self::Audio),
            _ => None,
        }
    }
    fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Text => "txt",
            Self::Audio => "wav",
        }
    }
}

/// One line of the transcript as written out.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Line {
    seconds: u64,
    speaker: &'static str,
    text: String,
}

/// Everything a document export holds, read from storage.
#[derive(Clone, Debug, Default)]
struct Meeting {
    title: String,
    seconds: u64,
    items: Vec<(String, bool)>,
    lines: Vec<Line>,
    /// The transcript is the final one made after the meeting.
    final_made: bool,
    messages: Vec<(String, String)>,
    /// The summary the Meeting assistant wrote, if any.
    summary: String,
}

/// Writes the session to the Downloads folder and returns the file's path.
/// `offset_minutes` is the local time zone's offset from UTC, for the date.
pub fn export_session(
    settings_dir: &Path,
    session_id: i64,
    format: ExportFormat,
    offset_minutes: i32,
) -> Result<PathBuf, String> {
    let downloads = downloads_folder()?;
    let db = Persistence::open_with_busy_timeout(
        settings_dir.join("phorminx.db"),
        Duration::from_secs(2),
    )
    .map_err(|_| "Meeting storage could not open.")?;
    if db
        .history()
        .retention()
        .map_err(|_| "Meeting storage could not be read.")?
        == RetentionPolicy::Disabled
    {
        return Err("Saved meetings are off while history is off.".into());
    }
    let record = db
        .meetings()
        .get(session_id)
        .map_err(|_| "This meeting could not be read.")?
        .ok_or("This meeting no longer exists.")?;
    let date = local_date(record.created_at_ms, offset_minutes);
    let target = unique_path(
        &downloads,
        &format!("{} {}", file_stem(&record.title), date.0),
        format.extension(),
    );
    if format == ExportFormat::Audio {
        let folder = db
            .meeting_final()
            .recording(session_id)
            .ok()
            .flatten()
            .filter(|recording| !recording.folder.is_empty())
            .and_then(|recording| meeting_recording::folder_path(settings_dir, &recording.folder))
            .ok_or("This meeting's audio is not kept. Choose how long to keep recordings in Settings › Meetings.")?;
        if let Err(message) = meeting_recording::export_wav(&folder, &target) {
            let _ = std::fs::remove_file(&target);
            return Err(message);
        }
        return Ok(target);
    }
    let meeting = read_meeting(&db, session_id, &record)?;
    let text = match format {
        ExportFormat::Markdown => markdown(&meeting, &date.1),
        _ => plain(&meeting, &date.1),
    };
    std::fs::write(&target, text).map_err(|_| "The file could not be saved in Downloads.")?;
    Ok(target)
}

fn downloads_folder() -> Result<PathBuf, String> {
    #[cfg(windows)]
    let folder = phorminx_windows::downloads_folder();
    #[cfg(not(windows))]
    let folder: Option<PathBuf> = None;
    folder
        .filter(|path| path.is_dir())
        .ok_or_else(|| "Your Downloads folder could not be found.".to_owned())
}

/// Only files this export wrote, inside Downloads, can be shown.
pub fn show_in_folder(path: &Path) -> Result<(), String> {
    let downloads = downloads_folder()?;
    let canonical = path
        .canonicalize()
        .map_err(|_| "That file is no longer there.")?;
    let inside = downloads
        .canonicalize()
        .is_ok_and(|folder| canonical.starts_with(folder));
    let ours = matches!(
        canonical.extension().and_then(|e| e.to_str()),
        Some("md" | "txt" | "wav")
    );
    if !inside || !ours {
        return Err("That file cannot be shown.".into());
    }
    #[cfg(windows)]
    return phorminx_windows::show_in_folder(path)
        .map_err(|()| "File Explorer could not open.".to_owned());
    #[cfg(not(windows))]
    Err("File Explorer could not open.".into())
}

fn read_meeting(
    db: &Persistence,
    session_id: i64,
    record: &phorminx_persistence::MeetingRecord,
) -> Result<Meeting, String> {
    let unreadable = || "This meeting could not be read.".to_owned();
    let mut meeting = Meeting {
        title: if record.title.trim().is_empty() {
            "Untitled session".into()
        } else {
            record.title.clone()
        },
        seconds: record.committed_sample / meeting_recording::RATE,
        ..Meeting::default()
    };
    if let Some(plan) = db.meeting_plans().for_session(session_id).ok().flatten() {
        meeting.items = plan.items.into_iter().map(|i| (i.text, i.done)).collect();
    }
    let finals = db.meeting_final();
    if let Ok(Some((summary, _))) = finals.summary(session_id) {
        meeting.summary = summary;
    }
    let final_done = finals
        .recording(session_id)
        .ok()
        .flatten()
        .is_some_and(|r| r.final_state == FinalTranscriptState::Done);
    if final_done {
        let mut first = 0;
        loop {
            let page = finals
                .segments(session_id, first, 500)
                .map_err(|_| unreadable())?;
            let full = page.len() == 500;
            first += page.len() as u64;
            meeting.lines.extend(page.into_iter().map(|line| Line {
                seconds: line.start_sample / meeting_recording::RATE,
                speaker: speaker_of_source(&line.source),
                text: line.text,
            }));
            if !full {
                break;
            }
        }
        meeting.final_made = true;
    } else {
        let mut after = None;
        loop {
            let page = db
                .meetings()
                .segments(session_id, after, 100)
                .map_err(|_| unreadable())?;
            let Some(last) = page.last() else {
                break;
            };
            after = Some(last.sequence);
            let full = page.len() == 100;
            for segment in page {
                meeting
                    .lines
                    .extend(live_lines(&segment.text, segment.start_sample));
            }
            if !full {
                break;
            }
        }
    }
    let mut after = None;
    loop {
        let page = db
            .meetings()
            .messages(session_id, after, 100)
            .map_err(|_| unreadable())?;
        let Some(last) = page.last() else {
            break;
        };
        after = Some(last.id);
        let full = page.len() == 100;
        for message in page {
            let mut text = message.text;
            if message.text_truncated {
                let mut offset = text.chars().count();
                while let Ok(Some(more)) =
                    db.meetings()
                        .message_text(session_id, message.id, offset, 16 * 1024)
                {
                    if more.is_empty() {
                        break;
                    }
                    offset += more.chars().count();
                    text.push_str(&more);
                }
            }
            if text.trim().is_empty() {
                continue;
            }
            let role = if message.role == "user" {
                "You"
            } else {
                "Assistant"
            };
            meeting.messages.push((role.to_owned(), text));
        }
        if !full {
            break;
        }
    }
    Ok(meeting)
}

fn speaker_of_source(source: &str) -> &'static str {
    match source {
        "mic" => "You",
        "system" => "Others",
        _ => "",
    }
}

/// Live segments keep their source times: `[01:02.345 · Computer audio] hello`.
fn live_lines(text: &str, start_sample: u64) -> Vec<Line> {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        let parsed = raw
            .strip_prefix('[')
            .and_then(|rest| rest.split_once("] "))
            .and_then(|(stamp, body)| {
                let (time, label) = stamp.split_once(" · ")?;
                let seconds = parse_stamp(time)?;
                let label = label.to_lowercase();
                let speaker = if label.starts_with("you") || label.contains("microphone") {
                    "You"
                } else if label.contains("computer") {
                    "Others"
                } else {
                    ""
                };
                Some((seconds, speaker, body.trim()))
            });
        let (seconds, speaker, body) =
            parsed.unwrap_or((start_sample / meeting_recording::RATE, "", raw));
        if !body.is_empty() {
            lines.push(Line {
                seconds,
                speaker,
                text: body.to_owned(),
            });
        }
    }
    lines
}

/// `mm:ss`, `mm:ss.mmm` or `h:mm:ss` into seconds.
fn parse_stamp(time: &str) -> Option<u64> {
    let time = time.split('.').next()?;
    let mut seconds = 0;
    for part in time.split(':') {
        seconds = seconds * 60 + part.trim().parse::<u64>().ok()?;
    }
    Some(seconds)
}

fn clock(seconds: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}

fn duration_text(seconds: u64) -> String {
    let minutes = (seconds + 30) / 60;
    if minutes >= 60 {
        format!("{} h {} min", minutes / 60, minutes % 60)
    } else {
        format!("{} min", minutes.max(1))
    }
}

fn markdown(meeting: &Meeting, date: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# {}\n", meeting.title.replace('\n', " "));
    let _ = writeln!(out, "{date} · {}\n", duration_text(meeting.seconds));
    if !meeting.summary.trim().is_empty() {
        let _ = writeln!(out, "## Summary\n\n{}\n", meeting.summary.trim());
    }
    if !meeting.items.is_empty() {
        let _ = writeln!(out, "## Important items\n");
        for (text, done) in &meeting.items {
            let _ = writeln!(out, "- [{}] {}", if *done { "x" } else { " " }, text);
        }
        out.push('\n');
    }
    let _ = writeln!(out, "## Transcript\n");
    if meeting.final_made {
        let _ = writeln!(
            out,
            "_Final transcript, made from the recording after the meeting._\n"
        );
    }
    if meeting.lines.is_empty() {
        let _ = writeln!(out, "_Nothing was transcribed._\n");
    }
    for line in &meeting.lines {
        let who = if line.speaker.is_empty() {
            String::new()
        } else {
            format!(" · {}", line.speaker)
        };
        let _ = writeln!(out, "**{}{}** {}\n", clock(line.seconds), who, line.text);
    }
    if !meeting.messages.is_empty() {
        let _ = writeln!(out, "## Assistant\n");
        for (role, text) in &meeting.messages {
            let _ = writeln!(out, "**{role}:** {}\n", text.trim());
        }
    }
    out
}

fn plain(meeting: &Meeting, date: &str) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "{}", meeting.title.replace('\n', " "));
    let _ = writeln!(out, "{date} · {}\n", duration_text(meeting.seconds));
    if !meeting.summary.trim().is_empty() {
        let _ = writeln!(out, "SUMMARY\n{}\n", meeting.summary.trim());
    }
    if !meeting.items.is_empty() {
        let _ = writeln!(out, "IMPORTANT ITEMS");
        for (text, done) in &meeting.items {
            let _ = writeln!(out, "[{}] {}", if *done { "x" } else { " " }, text);
        }
        out.push('\n');
    }
    let _ = writeln!(
        out,
        "{}",
        if meeting.final_made {
            "TRANSCRIPT (final, made from the recording after the meeting)"
        } else {
            "TRANSCRIPT"
        }
    );
    for line in &meeting.lines {
        let who = if line.speaker.is_empty() {
            String::new()
        } else {
            format!(" {}:", line.speaker)
        };
        let _ = writeln!(out, "[{}]{} {}", clock(line.seconds), who, line.text);
    }
    if !meeting.messages.is_empty() {
        let _ = writeln!(out, "\nASSISTANT");
        for (role, text) in &meeting.messages {
            let _ = writeln!(out, "{role}: {}\n", text.trim());
        }
    }
    out.replace('\n', "\r\n")
}

/// `(2026-12-08, "Tuesday 8 December 2026, 14:03")` in local time.
fn local_date(ms: i64, offset_minutes: i32) -> (String, String) {
    let seconds = ms.div_euclid(1000) + i64::from(offset_minutes.clamp(-14 * 60, 14 * 60)) * 60;
    let days = seconds.div_euclid(86_400);
    let time = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    const MONTHS: [&str; 12] = [
        "January",
        "February",
        "March",
        "April",
        "May",
        "June",
        "July",
        "August",
        "September",
        "October",
        "November",
        "December",
    ];
    const WEEKDAYS: [&str; 7] = [
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
        "Wednesday",
    ];
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!(
            "{} {day} {} {year}, {:02}:{:02}",
            WEEKDAYS[days.rem_euclid(7) as usize],
            MONTHS[(month - 1) as usize],
            time / 3600,
            (time % 3600) / 60
        ),
    )
}

/// Howard Hinnant's days-to-civil conversion.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// A title safe as a Windows file name.
fn file_stem(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let words = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut stem: String = words.chars().take(80).collect();
    stem = stem.trim_end_matches(['.', ' ']).to_owned();
    if stem.is_empty() {
        "Meeting".into()
    } else {
        stem
    }
}

fn unique_path(folder: &Path, stem: &str, extension: &str) -> PathBuf {
    let first = folder.join(format!("{stem}.{extension}"));
    if !first.exists() {
        return first;
    }
    (2..1000)
        .map(|n| folder.join(format!("{stem} ({n}).{extension}")))
        .find(|path| !path.exists())
        .unwrap_or(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_lines_keep_speakers_and_times() {
        let lines = live_lines(
            "[01:02.345 · Computer audio] hello there\n[01:05.000 · You / microphone] hi",
            0,
        );
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0].seconds, lines[0].speaker), (62, "Others"));
        assert_eq!((lines[1].seconds, lines[1].speaker), (65, "You"));
        let plain = live_lines("no stamp", 16_000 * 90);
        assert_eq!((plain[0].seconds, plain[0].speaker), (90, ""));
    }

    #[test]
    fn documents_read_well() {
        let meeting = Meeting {
            title: "Weekly sync".into(),
            seconds: 1800,
            items: vec![("Launch date".into(), true)],
            lines: vec![Line {
                seconds: 62,
                speaker: "You",
                text: "Thursday works.".into(),
            }],
            final_made: true,
            messages: vec![("You".into(), "Who signs?".into())],
            summary: "Launch moves to Thursday.".into(),
        };
        let md = markdown(&meeting, "Tuesday 8 December 2026, 14:03");
        assert!(md.starts_with("# Weekly sync\n"));
        assert!(md.contains("- [x] Launch date"));
        assert!(md.find("## Summary").unwrap() < md.find("## Important items").unwrap());
        assert!(md.contains("Launch moves to Thursday."));
        assert!(md.contains("**00:01:02 · You** Thursday works."));
        assert!(md.contains("**You:** Who signs?"));
        let text = plain(&meeting, "today");
        assert!(text.contains("[00:01:02] You: Thursday works.\r\n"));
        assert_eq!(
            local_date(1_796_688_000_000, 60).0,
            "2026-12-08",
            "2026-12-08 00:00 UTC is still that day at UTC+1"
        );
        assert!(
            local_date(1_796_688_000_000, 0)
                .1
                .starts_with("Tuesday 8 December 2026")
        );
        assert_eq!(file_stem("a/b: c?"), "a b c");
        assert_eq!(file_stem("..."), "Meeting");
    }
}
