//! A meeting's kept recording and the final transcript made from it after the
//! meeting ends. The live transcript in `meeting_segments` is never changed;
//! the final transcript is stored beside it.
use rusqlite::{Connection, OptionalExtension, params};

use crate::{HistoryRepository, PersistenceError, Result, RetentionPolicy};

const MAX_LINE_BYTES: usize = 64 * 1024;
const MAX_DETAIL_BYTES: usize = 500;

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meeting_recordings (
 session_id INTEGER PRIMARY KEY REFERENCES meeting_sessions(id) ON DELETE CASCADE,
 folder TEXT NOT NULL,
 created_at_ms INTEGER NOT NULL,
 keep_until_ms INTEGER,
 delete_after_final INTEGER NOT NULL DEFAULT 1,
 final_state TEXT NOT NULL DEFAULT 'pending' CHECK(final_state IN ('pending','running','done','failed','off')),
 final_detail TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS meeting_final_segments (
 session_id INTEGER NOT NULL REFERENCES meeting_sessions(id) ON DELETE CASCADE,
 sequence INTEGER NOT NULL,
 source TEXT NOT NULL CHECK(source IN ('mic','system','')),
 start_sample INTEGER NOT NULL,
 end_sample INTEGER NOT NULL,
 text TEXT NOT NULL,
 heard TEXT,
 PRIMARY KEY(session_id, sequence),
 CHECK(start_sample >= 0 AND end_sample >= start_sample)
);
CREATE TABLE IF NOT EXISTS meeting_summaries (
 session_id INTEGER PRIMARY KEY REFERENCES meeting_sessions(id) ON DELETE CASCADE,
 text TEXT NOT NULL,
 written_by TEXT NOT NULL DEFAULT ''
);
"#;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FinalTranscriptState {
    Pending,
    Running,
    Done,
    Failed,
    /// The final transcript was off when the meeting ended; only the audio is kept.
    Off,
}

impl FinalTranscriptState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Off => "off",
        }
    }
    fn from_db(value: &str) -> rusqlite::Result<Self> {
        Ok(match value {
            "pending" => Self::Pending,
            "running" => Self::Running,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "off" => Self::Off,
            _ => return Err(rusqlite::Error::InvalidQuery),
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MeetingRecordingRecord {
    pub session_id: i64,
    /// Folder name under the recordings directory; empty once the audio was deleted.
    pub folder: String,
    pub created_at_ms: i64,
    /// When the audio is deleted; None keeps it until the session is deleted.
    pub keep_until_ms: Option<i64>,
    /// The audio goes as soon as the final transcript is made.
    pub delete_after_final: bool,
    pub final_state: FinalTranscriptState,
    pub final_detail: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FinalSegmentRecord {
    pub sequence: u64,
    /// `mic`, `system`, or empty for a single unnamed source.
    pub source: String,
    pub start_sample: u64,
    pub end_sample: u64,
    pub text: String,
    /// What recognition heard, when the cleanup changed the line.
    pub heard: Option<String>,
}

pub struct MeetingFinalRepository<'a> {
    connection: &'a Connection,
}

impl<'a> MeetingFinalRepository<'a> {
    pub(crate) fn new(connection: &'a Connection) -> Self {
        Self { connection }
    }

    /// Notes that a session's audio is being kept in `folder`. Refused while
    /// history is off: nothing about a meeting is kept then.
    pub fn start_recording(
        &self,
        session_id: i64,
        folder: &str,
        now_ms: i64,
        keep_until_ms: Option<i64>,
        delete_after_final: bool,
        final_transcript: bool,
    ) -> Result<bool> {
        if folder.is_empty()
            || folder.len() > 80
            || !folder
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return Err(invalid("recording_folder", "invalid folder name"));
        }
        if HistoryRepository::new(self.connection).retention()? == RetentionPolicy::Disabled {
            return Ok(false);
        }
        let state = if final_transcript {
            FinalTranscriptState::Pending
        } else {
            FinalTranscriptState::Off
        };
        Ok(self.connection.execute(
            "INSERT INTO meeting_recordings(session_id,folder,created_at_ms,keep_until_ms,delete_after_final,final_state) SELECT id,?2,?3,?4,?5,?6 FROM meeting_sessions WHERE id=?1 ON CONFLICT(session_id) DO NOTHING",
            params![session_id, folder, now_ms, keep_until_ms, delete_after_final, state.as_str()],
        )? > 0)
    }

    pub fn recording(&self, session_id: i64) -> Result<Option<MeetingRecordingRecord>> {
        Ok(self
            .connection
            .query_row(
                "SELECT session_id,folder,created_at_ms,keep_until_ms,delete_after_final,final_state,final_detail FROM meeting_recordings WHERE session_id=?1",
                [session_id],
                recording_row,
            )
            .optional()?)
    }

    pub fn recordings(&self) -> Result<Vec<MeetingRecordingRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT session_id,folder,created_at_ms,keep_until_ms,delete_after_final,final_state,final_detail FROM meeting_recordings ORDER BY session_id",
        )?;
        Ok(statement
            .query_map([], recording_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn set_final_state(
        &self,
        session_id: i64,
        state: FinalTranscriptState,
        detail: &str,
    ) -> Result<bool> {
        let detail: String = detail.chars().take(MAX_DETAIL_BYTES / 4).collect();
        Ok(self.connection.execute(
            "UPDATE meeting_recordings SET final_state=?2,final_detail=?3 WHERE session_id=?1",
            params![session_id, state.as_str(), detail],
        )? > 0)
    }

    /// The meeting's summary (Saved sessions › Summary), replacing any earlier one.
    pub fn set_summary(&self, session_id: i64, text: &str, written_by: &str) -> Result<()> {
        let text: String = text.trim().chars().take(MAX_LINE_BYTES / 4).collect();
        let written_by: String = written_by.chars().take(80).collect();
        self.connection.execute(
            "INSERT INTO meeting_summaries(session_id,text,written_by) VALUES(?1,?2,?3)              ON CONFLICT(session_id) DO UPDATE SET text=excluded.text,written_by=excluded.written_by",
            params![session_id, text, written_by],
        )?;
        Ok(())
    }

    /// The summary and who wrote it, if one was written.
    pub fn summary(&self, session_id: i64) -> Result<Option<(String, String)>> {
        Ok(self
            .connection
            .query_row(
                "SELECT text,written_by FROM meeting_summaries WHERE session_id=?1",
                [session_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    /// The audio was deleted; the final transcript and its state stay.
    pub fn forget_audio(&self, session_id: i64) -> Result<bool> {
        Ok(self.connection.execute(
            "UPDATE meeting_recordings SET folder='' WHERE session_id=?1",
            [session_id],
        )? > 0)
    }

    /// Replaces the session's final transcript in one transaction.
    pub fn replace_segments(&self, session_id: i64, lines: &[FinalSegmentRecord]) -> Result<()> {
        for line in lines {
            if !matches!(line.source.as_str(), "mic" | "system" | "")
                || line.end_sample < line.start_sample
            {
                return Err(invalid("final_segment", "invalid segment"));
            }
            bounded("final_segment_text", &line.text, MAX_LINE_BYTES)?;
            if let Some(heard) = &line.heard {
                bounded("final_segment_heard", heard, MAX_LINE_BYTES)?;
            }
        }
        let tx = rusqlite::Transaction::new_unchecked(
            self.connection,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        tx.execute(
            "DELETE FROM meeting_final_segments WHERE session_id=?1",
            [session_id],
        )?;
        for (index, line) in lines.iter().enumerate() {
            tx.execute(
                "INSERT INTO meeting_final_segments(session_id,sequence,source,start_sample,end_sample,text,heard) VALUES(?1,?2,?3,?4,?5,?6,?7)",
                params![
                    session_id,
                    index as i64,
                    line.source,
                    number(line.start_sample)?,
                    number(line.end_sample)?,
                    line.text,
                    line.heard
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn segments(
        &self,
        session_id: i64,
        first_sequence: u64,
        limit: usize,
    ) -> Result<Vec<FinalSegmentRecord>> {
        let mut statement = self.connection.prepare(
            "SELECT sequence,source,start_sample,end_sample,text,heard FROM meeting_final_segments WHERE session_id=?1 AND sequence>=?2 ORDER BY sequence LIMIT ?3",
        )?;
        Ok(statement
            .query_map(
                params![session_id, number(first_sequence)?, limit.min(500) as i64],
                |r| {
                    Ok(FinalSegmentRecord {
                        sequence: r.get(0)?,
                        source: r.get(1)?,
                        start_sample: r.get(2)?,
                        end_sample: r.get(3)?,
                        text: r.get(4)?,
                        heard: r.get(5)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

fn recording_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<MeetingRecordingRecord> {
    Ok(MeetingRecordingRecord {
        session_id: r.get(0)?,
        folder: r.get(1)?,
        created_at_ms: r.get(2)?,
        keep_until_ms: r.get(3)?,
        delete_after_final: r.get(4)?,
        final_state: FinalTranscriptState::from_db(&r.get::<_, String>(5)?)?,
        final_detail: r.get(6)?,
    })
}

fn invalid(field: &'static str, reason: &'static str) -> PersistenceError {
    PersistenceError::Validation { field, reason }
}
fn number(n: u64) -> Result<i64> {
    i64::try_from(n).map_err(|_| invalid("meeting_sample", "out of range"))
}
fn bounded(field: &'static str, text: &str, max_bytes: usize) -> Result<()> {
    if text.len() > max_bytes {
        return Err(PersistenceError::TextLimitExceeded {
            field,
            max_bytes,
            actual_bytes: text.len(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Persistence;

    fn line(sequence: u64, text: &str) -> FinalSegmentRecord {
        FinalSegmentRecord {
            sequence,
            source: "mic".into(),
            start_sample: sequence * 100,
            end_sample: sequence * 100 + 50,
            text: text.into(),
            heard: None,
        }
    }

    #[test]
    fn summary_is_kept_per_session_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let db = Persistence::open(dir.path().join("p.db")).unwrap();
        db.history()
            .set_retention(RetentionPolicy::Indefinite, 1)
            .unwrap();
        let id = db.meetings().create("Sync", "mic", 1).unwrap().unwrap();
        let finals = db.meeting_final();
        assert_eq!(finals.summary(id).unwrap(), None);
        finals.set_summary(id, " first ", "qwen").unwrap();
        finals.set_summary(id, "second", "Claude").unwrap();
        assert_eq!(finals.summary(id).unwrap(), Some(("second".into(), "Claude".into())));
    }

    #[test]
    fn recording_and_final_transcript_follow_the_session() {
        let dir = tempfile::tempdir().unwrap();
        let db = Persistence::open(dir.path().join("p.db")).unwrap();
        db.history()
            .set_retention(RetentionPolicy::Indefinite, 1)
            .unwrap();
        let id = db.meetings().create("Sync", "mic", 1).unwrap().unwrap();
        let finals = db.meeting_final();
        assert!(
            finals
                .start_recording(id, "rec-1", 2, None, true, true)
                .unwrap()
        );
        // A second start for the same session keeps the first.
        assert!(
            !finals
                .start_recording(id, "rec-2", 3, None, true, true)
                .unwrap()
        );
        assert!(
            finals
                .start_recording(id, "../x", 3, None, true, true)
                .is_err()
        );
        let record = finals.recording(id).unwrap().unwrap();
        assert_eq!(record.folder, "rec-1");
        assert_eq!(record.final_state, FinalTranscriptState::Pending);

        finals
            .replace_segments(id, &[line(0, "one"), line(1, "two")])
            .unwrap();
        finals.replace_segments(id, &[line(0, "only")]).unwrap();
        let lines = finals.segments(id, 0, 10).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "only");

        finals
            .set_final_state(id, FinalTranscriptState::Done, "")
            .unwrap();
        finals.forget_audio(id).unwrap();
        let record = finals.recording(id).unwrap().unwrap();
        assert_eq!(record.folder, "");
        assert_eq!(record.final_state, FinalTranscriptState::Done);

        db.meetings().delete(id).unwrap();
        assert!(finals.recording(id).unwrap().is_none());
        assert!(finals.segments(id, 0, 10).unwrap().is_empty());
    }
}
