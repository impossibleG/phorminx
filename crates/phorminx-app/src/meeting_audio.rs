//! Meeting recognition owns a separate capture pump, never an AI request.
//! Cutoffs are sample positions, not string offsets or guesses about words.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use phorminx_audio::{
    CaptureObserver, ExtendedCaptureConfig, ExtendedCaptureFactory, ExtendedCapturedAudio,
    ExtendedRecording,
};
use phorminx_core::{AudioClip, TranscriptionOptions};
use phorminx_session::{AudioSpan, SampleRange};
use phorminx_vosk::{FinalizedSegment as VoskFinalizedSegment, VoskModel, VoskSession};
use phorminx_whisper::{WhisperBackendPreference, WhisperRecognizer};

use crate::meeting_recording::{RecordTo, RecordingWriter};
use crate::settings::{AccurateBackendPreference, RecognitionMode, RecognitionSettings};

const RATE: u64 = 16_000;
const MIN_ACCURATE: u64 = 2 * RATE;
const MAX_ACCURATE: u64 = 12 * RATE;
const LOOKAHEAD: u64 = RATE / 2;
const INSTANT_BATCH: u64 = RATE / 4;
// Silence endpoints remain immediate; this is the maximum uninterrupted
// provisional interval before we finalize a stable prefix. Meeting settings
// can choose 3 to 12 seconds; older builds always used 12.
pub const DEFAULT_LOCK_IN_SECS: u32 = 5;
pub const MIN_LOCK_IN_SECS: u32 = 3;
pub const MAX_LOCK_IN_SECS: u32 = 12;
#[cfg(test)]
const INSTANT_ROLLOVER: u64 = DEFAULT_LOCK_IN_SECS as u64 * RATE;
const INSTANT_OVERLAP: u64 = RATE;
const INSTANT_RETRY_DELAY: u64 = 2 * RATE;
const MAX_PENDING_CUTOFFS: usize = 32;

#[path = "meeting_dual.rs"]
mod dual;

/// Both inputs own separate recognition sessions; the coordinator only merges text.
pub enum MeetingAudioService {
    Single(SingleAudioService),
    Dual(Box<Mutex<dual::DualAudioService>>),
}
impl MeetingAudioService {
    pub fn start(
        settings: RecognitionSettings,
        source: MeetingAudioSource,
        device: Option<String>,
        scratch: PathBuf,
    ) -> Result<Self, String> {
        let (output_device, microphone_device) = if source == MeetingAudioSource::Microphone {
            (None, device)
        } else {
            (device, None)
        };
        Self::start_with_devices(
            settings,
            source,
            output_device,
            microphone_device,
            scratch,
            DEFAULT_LOCK_IN_SECS,
            None,
        )
    }

    /// `record` keeps the committed audio, encrypted, for the final transcript.
    pub fn start_with_devices(
        settings: RecognitionSettings,
        source: MeetingAudioSource,
        output_device: Option<String>,
        microphone_device: Option<String>,
        scratch: PathBuf,
        lock_in_secs: u32,
        record: Option<RecordTo>,
    ) -> Result<Self, String> {
        if source == MeetingAudioSource::Both {
            Ok(Self::Dual(Box::new(Mutex::new(
                dual::DualAudioService::start(
                    settings,
                    output_device,
                    microphone_device,
                    scratch,
                    lock_in_secs,
                    record,
                )?,
            ))))
        } else {
            let device = if source == MeetingAudioSource::Microphone {
                microphone_device
            } else {
                output_device
            };
            let record = record.map(|to| {
                let name = if source == MeetingAudioSource::Microphone {
                    "microphone"
                } else {
                    "computer"
                };
                (to.file(name), to.epoch)
            });
            SingleAudioService::start(settings, source, device, scratch, lock_in_secs, record)
                .map(Self::Single)
        }
    }
    pub fn request_cutoff(&self, id: u64) -> Result<u64, String> {
        match self {
            Self::Single(audio) => audio.request_cutoff(id),
            Self::Dual(audio) => audio
                .lock()
                .map_err(|_| "Meeting coordinator unavailable.")?
                .request_cutoff(id),
        }
    }
    pub fn stop(&self) -> Result<(), String> {
        match self {
            Self::Single(audio) => audio.stop(),
            Self::Dual(audio) => audio
                .lock()
                .map_err(|_| "Meeting coordinator unavailable.")?
                .stop(),
        }
    }
    /// Suppress the selected source in Phorminx's recognition path. This does
    /// not change another application's microphone or speaker state.
    pub fn set_mute(&self, microphone: bool, computer_audio: bool) -> Result<(), String> {
        match self {
            Self::Single(audio) => audio.set_muted(match audio.source {
                MeetingAudioSource::Microphone => microphone,
                MeetingAudioSource::SystemAudio => computer_audio,
                MeetingAudioSource::Both => unreachable!("dual capture has a coordinator"),
            }),
            Self::Dual(audio) => audio
                .lock()
                .map_err(|_| "Meeting coordinator unavailable.")?
                .set_mute(microphone, computer_audio),
        }
    }
    pub fn try_recv(&self) -> Option<MeetingAudioEvent> {
        match self {
            Self::Single(audio) => audio.try_recv(),
            Self::Dual(audio) => audio.lock().ok()?.try_recv(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MeetingAudioSource {
    Microphone,
    SystemAudio,
    Both,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MeetingAudioEvent {
    /// Source-local ownership plus its offset on the meeting's monotonic clock.
    SourceSegment {
        source: MeetingAudioSource,
        start_sample: u64,
        end_sample: u64,
        offset_sample: u64,
        text: String,
    },
    Ready,
    Warning {
        message: String,
    },
    /// Ephemeral preview, never sample ownership. Replaces the previous preview.
    Partial {
        start_sample: u64,
        text: String,
    },
    Progress {
        captured_samples: u64,
        committed_samples: u64,
    },
    /// Contiguous absolute sample ownership. Empty text legitimately owns silence.
    Segment {
        start_sample: u64,
        end_sample: u64,
        text: String,
    },
    CutoffReached {
        id: u64,
        sample: u64,
    },
    Stopped {
        sample: u64,
    },
    Error {
        message: String,
    },
}

#[derive(Default)]
struct Control {
    observer: Option<CaptureObserver>,
    started_at: Option<std::time::Instant>,
    cutoffs: VecDeque<(u64, u64)>,
    stop_at: Option<u64>,
    closed: bool,
    partial: Option<(u64, String)>,
    mute: MuteTimeline,
}

/// Mute changes are stamped at the capture frontier. The decoder can lag many
/// seconds behind the device, so a current bool would reveal earlier muted
/// audio after a quick unmute. The history is pruned as ownership advances.
#[derive(Clone, Default)]
struct MuteTimeline {
    baseline: bool,
    changes: VecDeque<(u64, bool)>,
}

impl MuteTimeline {
    fn set(&mut self, sample: u64, muted: bool) -> Result<(), String> {
        if self.changes.back().is_some_and(|(last, _)| sample < *last) {
            return Err("Meeting audio timing changed; retry the mute control.".into());
        }
        let previous = self
            .changes
            .back()
            .map_or(self.baseline, |(_, value)| *value);
        if let Some((last_sample, last_value)) = self.changes.back_mut()
            && *last_sample == sample
        {
            *last_value = muted;
            if self.changes.len() == 1 && muted == self.baseline {
                self.changes.pop_back();
            }
            return Ok(());
        }
        if previous == muted {
            return Ok(());
        }
        if self.changes.len() >= 256 {
            return Err("Recognition needs to catch up before changing mute again.".into());
        }
        self.changes.push_back((sample, muted));
        Ok(())
    }

    fn prune(&mut self, committed: u64) {
        while self
            .changes
            .front()
            .is_some_and(|(sample, _)| *sample <= committed)
        {
            self.baseline = self.changes.pop_front().expect("front was present").1;
        }
    }

    fn mask(&self, span: AudioSpan) -> Result<AudioSpan, String> {
        let start = span.range().start();
        let end = span.range().end();
        let mut muted = self.baseline;
        let mut cursor = start;
        let mut ranges = Vec::new();
        for &(sample, value) in &self.changes {
            if sample <= start {
                muted = value;
            } else if sample < end {
                if muted {
                    ranges.push((cursor, sample));
                }
                cursor = sample;
                muted = value;
            } else {
                break;
            }
        }
        if muted {
            ranges.push((cursor, end));
        }
        if ranges.is_empty() {
            return Ok(span);
        }
        let mut samples = span.into_samples();
        for (from, to) in ranges {
            samples[(from - start) as usize..(to - start) as usize].fill(0.0);
        }
        AudioSpan::new(start, std::mem::take(&mut *samples))
            .map_err(|_| "Muted meeting audio could not be prepared.".into())
    }
}

/// Dropping requests shutdown without blocking the UI on native inference.
pub struct SingleAudioService {
    source: MeetingAudioSource,
    control: Arc<Mutex<Control>>,
    events: mpsc::Receiver<MeetingAudioEvent>,
}

impl SingleAudioService {
    fn set_muted(&self, muted: bool) -> Result<(), String> {
        let mut state = self
            .control
            .lock()
            .map_err(|_| "Meeting control is unavailable.")?;
        if state.closed || state.stop_at.is_some() {
            return Err("The meeting is stopping or stopped.".into());
        }
        let sample = state
            .observer
            .as_ref()
            .map_or(0, |observer| observer.progress().canonical_samples);
        state.mute.set(sample, muted)?;
        state.partial = None;
        Ok(())
    }
    /// Paths in `settings` must have been resolved against the settings store.
    /// `scratch_directory` is an empty ownership directory, not an audio archive;
    /// encrypted-spool fallback is explicitly disabled for meeting capture.
    pub fn start(
        settings: RecognitionSettings,
        source: MeetingAudioSource,
        device: Option<String>,
        scratch_directory: PathBuf,
        lock_in_secs: u32,
        record: Option<(PathBuf, std::time::Instant)>,
    ) -> Result<Self, String> {
        let control = Arc::new(Mutex::new(Control::default()));
        let worker_control = Arc::clone(&control);
        let (sender, events) = mpsc::channel();
        thread::Builder::new()
            .name("phorminx-meeting-audio".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run(settings, source, device, scratch_directory, lock_in_secs, record, &worker_control, &sender)
                })).unwrap_or_else(|_| Err("The meeting recognition worker failed unexpectedly. Captured text is retained.".into()));
                if let Ok(mut state) = worker_control.lock() {
                    if let Some(observer) = &state.observer {
                        observer.request_stop();
                    }
                    state.closed = true;
                }
                if let Err(message) = result {
                    let _ = sender.send(MeetingAudioEvent::Error { message });
                }
            })
            .map_err(|_| "Could not start the meeting audio worker.".to_owned())?;
        Ok(Self {
            source,
            control,
            events,
        })
    }

    /// The gate also covers decode-plan selection, preventing a racing decoder
    /// from committing past a cutoff before that cutoff enters its command queue.
    pub fn request_cutoff(&self, id: u64) -> Result<u64, String> {
        let mut state = self
            .control
            .lock()
            .map_err(|_| "Meeting control is unavailable.")?;
        if state.closed || state.stop_at.is_some() {
            return Err("The meeting is stopping or stopped.".into());
        }
        if state.cutoffs.len() >= MAX_PENDING_CUTOFFS {
            return Err("Please wait for pending transcript portions to finish.".into());
        }
        if state.cutoffs.iter().any(|(pending, _)| *pending == id) {
            return Err("This transcript portion is already pending.".into());
        }
        let observer = state
            .observer
            .as_ref()
            .ok_or("Meeting audio is still starting.")?;
        let sample = observer.progress().canonical_samples;
        state.cutoffs.push_back((id, sample));
        Ok(sample)
    }

    pub fn stop(&self) -> Result<(), String> {
        let mut state = self
            .control
            .lock()
            .map_err(|_| "Meeting control is unavailable.")?;
        if state.closed || state.stop_at.is_some() {
            return Ok(());
        }
        state.stop_at = Some(
            state
                .observer
                .as_ref()
                .map_or(0, |observer| observer.progress().canonical_samples),
        );
        if let Some(observer) = &state.observer {
            observer.request_stop();
        }
        Ok(())
    }

    pub fn try_recv(&self) -> Option<MeetingAudioEvent> {
        self.events.try_recv().ok().or_else(|| {
            self.control
                .lock()
                .ok()?
                .partial
                .take()
                .map(|(start_sample, text)| MeetingAudioEvent::Partial { start_sample, text })
        })
    }
}

impl Drop for SingleAudioService {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

enum Capture {
    Active(ExtendedRecording),
    Final(ExtendedCapturedAudio),
}
impl Capture {
    fn snapshot(&mut self, start: u64, end: u64) -> Result<AudioSpan, String> {
        let range = SampleRange::new(start, end).map_err(|_| "Invalid meeting audio range.")?;
        match self {
            Self::Active(recording) => recording.snapshot(range),
            Self::Final(recording) => recording.snapshot(range),
        }.map_err(|_| "Meeting audio could not be read. The input device or recognition backlog needs attention.".into())
    }
    fn acknowledge(&self, sample: u64) {
        if let Self::Active(recording) = self {
            recording.ownership_acknowledger().acknowledge(sample);
        }
    }
}

enum Decoder {
    Instant {
        model: VoskModel,
        session: Option<VoskSession>,
        origin: u64,
        accepted: u64,
        rollover_at: u64,
        /// Samples of nonstop speech before a stable prefix is locked in.
        rollover: u64,
    },
    Accurate {
        recognizer: WhisperRecognizer,
        language: String,
        attempted_through: u64,
        provisional: (u64, String),
    },
}

impl Decoder {
    fn load(settings: &RecognitionSettings, lock_in_secs: u32) -> Result<Self, String> {
        let rollover = lock_in_samples(lock_in_secs);
        match settings.mode {
            RecognitionMode::Instant => {
                let model = VoskModel::load(&settings.instant_runtime_path, &settings.instant_model_path, &settings.language)
                    .map_err(|_| "Instant recognition could not load. Check its runtime, model, and language in Models.".to_owned())?;
                let session = model
                    .session(RATE as u32)
                    .map_err(|_| "Instant recognition could not create a session.")?;
                Ok(Self::Instant {
                    model,
                    session: Some(session),
                    origin: 0,
                    accepted: 0,
                    rollover_at: rollover,
                    rollover,
                })
            }
            RecognitionMode::Accurate => {
                let backend = match settings.accurate_backend {
                    AccurateBackendPreference::Auto => WhisperBackendPreference::Auto,
                    AccurateBackendPreference::Cpu => WhisperBackendPreference::Cpu,
                    AccurateBackendPreference::Vulkan => WhisperBackendPreference::Vulkan,
                };
                let recognizer = WhisperRecognizer::load_with_backend(&settings.model_path, backend)
                    .map_err(|_| "Accurate recognition could not load. Check its model and compute backend in Models.".to_owned())?;
                recognizer.set_vocabulary_hint(settings.vocabulary_hint.clone());
                // Whisper expects its primary language code, unlike the Vosk model selector.
                let language = settings
                    .language
                    .split('-')
                    .next()
                    .unwrap_or("en")
                    .to_owned();
                Ok(Self::Accurate {
                    recognizer,
                    language,
                    attempted_through: 0,
                    provisional: (0, String::new()),
                })
            }
        }
    }

    fn next_start(&self, committed: u64) -> u64 {
        match self {
            Self::Instant { accepted, .. } => *accepted,
            Self::Accurate { .. } => committed,
        }
    }

    fn plan(
        &self,
        committed: u64,
        available: u64,
        boundary: Option<u64>,
    ) -> Option<(u64, u64, bool)> {
        let plan = plan_range(
            self.next_start(committed),
            available,
            boundary,
            matches!(self, Self::Instant { .. }),
        )?;
        if let Self::Accurate {
            attempted_through, ..
        } = self
            && !should_attempt_accurate(plan.1, plan.2, *attempted_through)
        {
            return None;
        }
        Some(plan)
    }

    fn transcribe(
        &mut self,
        span: &AudioSpan,
        force: bool,
        committed: u64,
    ) -> Result<Option<(u64, String)>, String> {
        match self {
            Self::Instant {
                model,
                session,
                origin,
                accepted,
                rollover_at,
                rollover,
            } => {
                if *origin != committed || *accepted != span.range().start() {
                    return Err("Instant meeting audio ownership is not contiguous.".into());
                }
                let outcome = session
                    .as_mut()
                    .ok_or("Instant session is unavailable.")?
                    .accept_f32(span.samples())
                    .map_err(|_| {
                        "Instant recognition could not process meeting audio.".to_owned()
                    })?;
                *accepted = span.range().end();
                if let Some(segment) = outcome.endpoint {
                    if *origin + segment.end_sample != *accepted {
                        return Err("Instant meeting endpoint did not cover its audio.".into());
                    }
                    // An endpoint already owns the complete phrase. Starting a
                    // new session here keeps the periodic deadline relative to
                    // the current phrase, not to the start of the meeting.
                    *session = Some(model.session(RATE as u32).map_err(|_| {
                        "Instant recognition could not continue the meeting.".to_owned()
                    })?);
                    *origin = *accepted;
                    *rollover_at = origin.saturating_add(*rollover);
                    return Ok(Some((*accepted, segment.text)));
                }
                if !force && *accepted < *rollover_at {
                    return Ok(None);
                }
                // The rolling capture retains everything not committed. If
                // FinalResult fails, reset the decoder to the committed point;
                // the next loop replays the retained samples without dropping
                // or duplicating audio.
                let replacement = model.session(RATE as u32).map_err(|_| {
                    "Instant recognition could not continue the meeting.".to_owned()
                })?;
                let previous = session
                    .replace(replacement)
                    .ok_or("Instant session is unavailable.")?;
                let terminal = match previous.finish() {
                    Ok(terminal) => terminal,
                    Err(_) => {
                        *accepted = committed;
                        *rollover_at = span.range().end().saturating_add(INSTANT_RETRY_DELAY);
                        return Ok(None);
                    }
                };
                let result = if force {
                    Some((*accepted, terminal.text))
                } else {
                    stable_instant_prefix(*origin, *accepted, &terminal)
                };
                if let Some((through, text)) = result {
                    *origin = through;
                    *accepted = through;
                    *rollover_at = through.saturating_add(*rollover);
                    Ok(Some((through, text)))
                } else {
                    *accepted = committed;
                    *rollover_at = span.range().end().saturating_add(INSTANT_RETRY_DELAY);
                    Ok(None)
                }
            }
            Self::Accurate {
                recognizer,
                language,
                attempted_through,
                provisional,
            } => {
                *attempted_through = span.range().end();
                *provisional = (span.range().end(), String::new());
                if span.samples().iter().all(|sample| sample.abs() < 0.000_001) {
                    return Ok(Some((span.range().end(), String::new())));
                }
                let clip = AudioClip::new(span.samples().to_vec(), RATE as u32)
                    .map_err(|_| "Invalid meeting audio.")?;
                let detailed = recognizer
                    .transcribe_detailed(
                        &clip,
                        &TranscriptionOptions {
                            language: Some(language),
                            ..Default::default()
                        },
                        None,
                        None,
                    )
                    .map_err(|_| {
                        "Accurate recognition could not process meeting audio.".to_owned()
                    })?;
                if force {
                    return Ok(Some((
                        span.range().end(),
                        crate::incremental::strip_known_non_speech_annotations(
                            &detailed.transcript.text,
                        ),
                    )));
                }
                let stable_duration = span.range().len().saturating_sub(LOOKAHEAD);
                let mut text = String::new();
                let mut end = 0;
                let mut pending = String::new();
                let mut deferred = false;
                for segment in detailed.segments {
                    let segment_end = (segment.end.as_secs_f64() * RATE as f64).round() as u64;
                    // A crossing segment remains audio-owned and is decoded again
                    // with subsequent context. Never split its text proportionally.
                    if deferred || segment_end > stable_duration {
                        deferred = true;
                        pending = join_text(
                            &pending,
                            &crate::incremental::strip_known_non_speech_annotations(&segment.text),
                        );
                        continue;
                    }
                    if segment_end <= end {
                        continue;
                    }
                    text = join_text(
                        &text,
                        &crate::incremental::strip_known_non_speech_annotations(&segment.text),
                    );
                    end = segment_end;
                }
                *provisional = (span.range().start() + end, pending);
                Ok((end > 0).then_some((span.range().start() + end, text)))
            }
        }
    }

    fn flush_instant(&mut self, sample: u64) -> Result<Option<String>, String> {
        if let Self::Instant {
            model,
            session,
            origin,
            accepted,
            rollover_at,
            rollover,
        } = self
        {
            if *accepted != sample {
                return Err("Transcript cutoff was not fully processed.".into());
            }
            let tail = session
                .take()
                .ok_or("Instant session is unavailable.")?
                .finish()
                .map_err(|error| {
                    format!("Instant recognition could not finish the transcript portion: {error}.")
                })?;
            *origin = sample;
            *rollover_at = sample.saturating_add(*rollover);
            *session = Some(
                model
                    .session(RATE as u32)
                    .map_err(|_| "Instant recognition could not continue the meeting.")?,
            );
            return Ok(Some(tail.text));
        }
        Ok(None)
    }

    fn partial(&self, committed: u64) -> Option<(u64, String)> {
        match self {
            Self::Instant { session, .. } => {
                Some((committed, session.as_ref()?.partial_text().ok()?))
            }
            Self::Accurate { provisional, .. } => Some(provisional.clone()),
        }
    }
}

/// Out-of-range values (for example from a hand-edited file) are clamped.
fn lock_in_samples(seconds: u32) -> u64 {
    u64::from(seconds.clamp(MIN_LOCK_IN_SECS, MAX_LOCK_IN_SECS)) * RATE
}

fn stable_instant_prefix(
    origin: u64,
    accepted: u64,
    terminal: &VoskFinalizedSegment,
) -> Option<(u64, String)> {
    if terminal.start_sample != 0 || origin.checked_add(terminal.end_sample)? != accepted {
        return None;
    }
    let cutoff = accepted.saturating_sub(INSTANT_OVERLAP);
    if cutoff <= origin {
        return None;
    }
    let stable_words = terminal
        .words
        .iter()
        .take_while(|word| origin.saturating_add(word.end_sample) <= cutoff)
        .collect::<Vec<_>>();
    let (through, text) = if let Some(last) = stable_words.last() {
        (
            origin.saturating_add(last.end_sample),
            stable_words
                .iter()
                .map(|word| word.text.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        )
    } else if terminal.text.trim().is_empty() {
        (cutoff, String::new())
    } else {
        // Never acknowledge text that Vosk did not timestamp. The capture
        // still owns it, and the replacement recognizer will read it again.
        let first = terminal.words.first()?;
        (
            cutoff.min(origin.saturating_add(first.start_sample)),
            String::new(),
        )
    };
    (through > origin && through <= cutoff).then_some((through, text))
}

fn plan_range(
    start: u64,
    available: u64,
    boundary: Option<u64>,
    instant: bool,
) -> Option<(u64, u64, bool)> {
    let limit = boundary.unwrap_or(available).min(available);
    if limit <= start {
        return None;
    }
    let maximum = if instant { INSTANT_BATCH } else { MAX_ACCURATE };
    let end = limit.min(start.saturating_add(maximum));
    let force = boundary == Some(end) || (!instant && end - start == MAX_ACCURATE);
    if !instant && !force && end - start < MIN_ACCURATE {
        return None;
    }
    Some((start, end, force))
}

fn should_attempt_accurate(end: u64, force: bool, attempted_through: u64) -> bool {
    // A provisional timestamp tail should gain meaningful new context before
    // another full encoder pass. Explicit cutoffs always bypass this debounce.
    force || end.saturating_sub(attempted_through) >= MIN_ACCURATE
}

fn join_text(first: &str, second: &str) -> String {
    match (first.trim(), second.trim()) {
        ("", second) => second.to_owned(),
        (first, "") => first.to_owned(),
        (first, second) => format!("{first} {second}"),
    }
}

fn publish(
    sender: &mpsc::Sender<MeetingAudioEvent>,
    event: MeetingAudioEvent,
) -> Result<(), String> {
    sender
        .send(event)
        .map_err(|_| "The meeting view was closed.".into())
}

/// Keeps the audio a commit owns before it is released, muted spans silent.
/// A recording that fails stops quietly with one warning; the meeting goes on.
struct Recorder {
    writer: Option<RecordingWriter>,
}

impl Recorder {
    fn keep(
        &mut self,
        sender: &mpsc::Sender<MeetingAudioEvent>,
        capture: &mut Capture,
        mute: &MuteTimeline,
        start: u64,
        end: u64,
    ) {
        let Some(writer) = self.writer.as_mut() else {
            return;
        };
        let result = capture
            .snapshot(start, end)
            .and_then(|span| mute.mask(span))
            .and_then(|span| writer.append(start, span.samples()));
        if let Err(message) = result {
            self.writer = None;
            let _ = publish(
                sender,
                MeetingAudioEvent::Warning {
                    message: format!(
                        "The recording for the final transcript stopped: {message} The live transcript continues."
                    ),
                },
            );
        }
    }
}

fn commit(
    sender: &mpsc::Sender<MeetingAudioEvent>,
    capture: &mut Capture,
    recorder: &mut Recorder,
    mute: &MuteTimeline,
    committed: &mut u64,
    end: u64,
    text: String,
) -> Result<(), String> {
    if end <= *committed {
        return if text.trim().is_empty() {
            Ok(())
        } else {
            Err("Recognition produced text outside its audio ownership range.".into())
        };
    }
    recorder.keep(sender, capture, mute, *committed, end);
    publish(
        sender,
        MeetingAudioEvent::Segment {
            start_sample: *committed,
            end_sample: end,
            text,
        },
    )?;
    *committed = end;
    capture.acknowledge(end);
    Ok(())
}

fn run(
    settings: RecognitionSettings,
    source: MeetingAudioSource,
    device: Option<String>,
    scratch: PathBuf,
    lock_in_secs: u32,
    record: Option<(PathBuf, std::time::Instant)>,
    control: &Arc<Mutex<Control>>,
    sender: &mpsc::Sender<MeetingAudioEvent>,
) -> Result<(), String> {
    // Load once before opening audio; a loading model never consumes a rolling
    // recording's entire backlog allowance before it can begin decoding.
    let mut decoder = Decoder::load(&settings, lock_in_secs)?;
    {
        let state = control
            .lock()
            .map_err(|_| "Meeting control is unavailable.")?;
        if state.stop_at.is_some() {
            return publish(sender, MeetingAudioEvent::Stopped { sample: 0 });
        }
    }
    let mut config = ExtendedCaptureConfig::new(scratch);
    // This is bounded outstanding audio, not a duration limit: committed audio
    // is continuously reclaimed, permitting arbitrary meeting duration.
    config.short_memory_limit = Duration::from_secs(120);
    config.spill_uncommitted_to_disk = false;
    let factory = ExtendedCaptureFactory::new(config)
        .map_err(|_| "Meeting audio storage could not be prepared.")?;
    let started_at = std::time::Instant::now();
    let recording = match source { MeetingAudioSource::Microphone => factory.start_input(device.as_deref()), MeetingAudioSource::SystemAudio => factory.start_output_loopback(device.as_deref()), MeetingAudioSource::Both => unreachable!("dual capture is coordinated above the single-source worker") }
        .map_err(|_| "The selected meeting audio device could not be opened. Check the device and its availability.".to_owned())?;
    let observer = recording.observer();
    {
        let mut state = control
            .lock()
            .map_err(|_| "Meeting control is unavailable.")?;
        state.observer = Some(observer.clone());
        state.started_at = Some(started_at);
        if state.stop_at.is_some() {
            observer.request_stop();
        }
    }
    let mut capture = Some(Capture::Active(recording));
    let mut recorder = Recorder { writer: None };
    if let Some((path, epoch)) = record {
        let offset =
            (started_at.saturating_duration_since(epoch).as_secs_f64() * RATE as f64) as u64;
        match RecordingWriter::create(&path, offset) {
            Ok(writer) => recorder.writer = Some(writer),
            Err(message) => publish(
                sender,
                MeetingAudioEvent::Warning {
                    message: format!(
                        "The recording for the final transcript could not start: {message} The live transcript continues."
                    ),
                },
            )?,
        }
    }
    publish(sender, MeetingAudioEvent::Ready)?;
    let mut committed = 0;
    let mut previous_available = 0;
    let mut previous_notice_count = 0;
    let mut partial_published = std::time::Instant::now();
    loop {
        let (available, boundary, plan, span, mute) = {
            let mut state = control
                .lock()
                .map_err(|_| "Meeting control is unavailable.")?;
            let progress = observer.progress();
            if progress.sticky_fault.is_some() || progress.dropped_native_frames != 0 {
                return Err(format!(
                    "Meeting capture failed: {}{}. Captured text remains available.",
                    progress
                        .sticky_fault
                        .map(|fault| fault.to_string())
                        .unwrap_or_else(|| "capture queue lost frames".into()),
                    progress
                        .backend_failure
                        .map(|kind| format!(" [backend: {kind}]"))
                        .unwrap_or_default()
                ));
            }
            if progress.backend_notice_count != previous_notice_count {
                previous_notice_count = progress.backend_notice_count;
                let message = match progress.backend_notice {
                    Some("Xrun") if source == MeetingAudioSource::Microphone => {
                        "Microphone audio reported a timing discontinuity. Capture continues; some audio around the glitch may be missing."
                    }
                    Some("Xrun") => {
                        "Computer audio reported a timing discontinuity. Capture continues; some audio around the glitch may be missing."
                    }
                    Some("DeviceChanged") => {
                        "Windows rerouted the audio stream. Capture continues on the backend-selected device."
                    }
                    _ => {
                        "Windows declined real-time scheduling for audio. Capture continues; heavy system load may cause glitches."
                    }
                };
                publish(
                    sender,
                    MeetingAudioEvent::Warning {
                        message: message.into(),
                    },
                )?;
            }
            if state.stop_at.is_some() && matches!(capture, Some(Capture::Active(_))) {
                let Some(Capture::Active(recording)) = capture.take() else {
                    unreachable!()
                };
                let finalized = recording
                    .finalize()
                    .map_err(|_| "Meeting audio could not finalize its last portion.")?;
                // Stop flushes the resampler's pending native frames. These were
                // captured before Stop but not yet visible at a live cutoff.
                state.stop_at = Some(finalized.total_samples());
                capture = Some(Capture::Final(finalized));
            }
            let boundary = state
                .cutoffs
                .front()
                .map(|(_, sample)| *sample)
                .or(state.stop_at);
            let available = state.stop_at.unwrap_or(progress.canonical_samples);
            let plan = decoder.plan(committed, available, boundary);
            // Snapshot ownership is acquired before Stop can terminate the pump.
            // The gate is released before the expensive recognition call.
            let span = if let Some((start, end, _)) = plan {
                Some(
                    capture
                        .as_mut()
                        .ok_or("Meeting audio is unavailable.")?
                        .snapshot(start, end)?,
                )
            } else {
                None
            };
            (available, boundary, plan, span, state.mute.clone())
        };
        let current = capture.as_mut().ok_or("Meeting audio is unavailable.")?;
        if let (Some((_, _, force)), Some(span)) = (plan, span)
            && let Some((end, text)) = decoder.transcribe(&mute.mask(span)?, force, committed)?
        {
            commit(
                sender,
                current,
                &mut recorder,
                &mute,
                &mut committed,
                end,
                text,
            )?;
        }
        if let Ok(mut state) = control.lock() {
            state.mute.prune(committed);
        }
        if let Some(boundary) = boundary {
            if decoder.next_start(committed) == boundary
                && committed < boundary
                && let Some(text) = decoder.flush_instant(boundary)?
            {
                commit(
                    sender,
                    current,
                    &mut recorder,
                    &mute,
                    &mut committed,
                    boundary,
                    text,
                )?;
            }
            if committed == boundary {
                let mut state = control
                    .lock()
                    .map_err(|_| "Meeting control is unavailable.")?;
                while state
                    .cutoffs
                    .front()
                    .is_some_and(|(_, sample)| *sample == committed)
                {
                    let (id, sample) = state.cutoffs.pop_front().expect("front was present");
                    publish(sender, MeetingAudioEvent::CutoffReached { id, sample })?;
                }
                if state.stop_at == Some(committed) && state.cutoffs.is_empty() {
                    return publish(sender, MeetingAudioEvent::Stopped { sample: committed });
                }
            }
        }
        if available != previous_available {
            publish(
                sender,
                MeetingAudioEvent::Progress {
                    captured_samples: available,
                    committed_samples: committed,
                },
            )?;
            previous_available = available;
        }
        if partial_published.elapsed() >= Duration::from_millis(250) {
            // One coalescing slot, not an event FIFO: a minimized/busy UI cannot
            // build an unbounded backlog of provisional versions.
            if let Ok(mut state) = control.lock() {
                state.partial = decoder.partial(committed);
            }
            partial_published = std::time::Instant::now();
        }
        // Avoid repeatedly decoding an unchanged provisional Accurate tail.
        if plan.is_none() || (boundary.is_none() && decoder.next_start(committed) < available) {
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_in_setting_is_clamped_and_defaults_to_five_seconds() {
        assert_eq!(INSTANT_ROLLOVER, 5 * RATE);
        assert_eq!(lock_in_samples(DEFAULT_LOCK_IN_SECS), 5 * RATE);
        assert_eq!(lock_in_samples(0), 3 * RATE);
        assert_eq!(lock_in_samples(8), 8 * RATE);
        assert_eq!(lock_in_samples(60), 12 * RATE);
        // A locked-in prefix must always leave room for the replayed overlap.
        assert!(lock_in_samples(MIN_LOCK_IN_SECS) > INSTANT_OVERLAP);
    }

    #[test]
    fn instant_rollover_commits_only_complete_words_before_overlap() {
        let origin = 32 * RATE;
        let cutoff = INSTANT_ROLLOVER - INSTANT_OVERLAP;
        let terminal = VoskFinalizedSegment {
            start_sample: 0,
            end_sample: INSTANT_ROLLOVER,
            text: "the meeting continues".into(),
            words: vec![
                phorminx_vosk::FinalizedWord {
                    text: "the".into(),
                    start_sample: 0,
                    end_sample: RATE,
                },
                phorminx_vosk::FinalizedWord {
                    text: "meeting".into(),
                    start_sample: RATE,
                    end_sample: cutoff - RATE,
                },
                phorminx_vosk::FinalizedWord {
                    text: "continues".into(),
                    start_sample: cutoff - RATE,
                    end_sample: cutoff + RATE / 2,
                },
            ],
        };
        let (through, text) =
            stable_instant_prefix(origin, origin + INSTANT_ROLLOVER, &terminal).unwrap();
        assert_eq!(through, origin + cutoff - RATE);
        assert_eq!(text, "the meeting");
    }

    #[test]
    fn instant_rollover_preserves_a_word_crossing_the_boundary() {
        let cutoff = INSTANT_ROLLOVER - INSTANT_OVERLAP;
        let terminal = VoskFinalizedSegment {
            start_sample: 0,
            end_sample: INSTANT_ROLLOVER,
            text: "later".into(),
            words: vec![phorminx_vosk::FinalizedWord {
                text: "later".into(),
                start_sample: cutoff - RATE,
                end_sample: cutoff + RATE / 2,
            }],
        };
        assert_eq!(
            stable_instant_prefix(0, INSTANT_ROLLOVER, &terminal),
            Some((cutoff - RATE, String::new()))
        );
        assert_eq!(
            stable_instant_prefix(RATE, RATE + INSTANT_ROLLOVER, &terminal),
            Some((cutoff, String::new()))
        );
    }

    #[test]
    fn instant_empty_rollover_advances_silence_but_invalid_accounting_replays() {
        let mut terminal = VoskFinalizedSegment {
            start_sample: 0,
            end_sample: INSTANT_ROLLOVER,
            text: String::new(),
            words: vec![],
        };
        assert_eq!(
            stable_instant_prefix(0, INSTANT_ROLLOVER, &terminal),
            Some((INSTANT_ROLLOVER - INSTANT_OVERLAP, String::new()))
        );
        terminal.end_sample -= 1;
        assert_eq!(stable_instant_prefix(0, INSTANT_ROLLOVER, &terminal), None);
        terminal.end_sample += 1;
        terminal.text = "untimed".into();
        assert_eq!(stable_instant_prefix(0, INSTANT_ROLLOVER, &terminal), None);
    }

    #[test]
    #[ignore = "requires installed local Vosk runtime and English model"]
    fn native_instant_meeting_silence_rolls_without_a_twenty_second_wait() {
        let settings = RecognitionSettings {
            mode: RecognitionMode::Instant,
            instant_runtime_path: std::env::var_os("PHORMINX_VOSK_RUNTIME").unwrap().into(),
            instant_model_path: std::env::var_os("PHORMINX_VOSK_MODEL").unwrap().into(),
            language: "en".into(),
            ..Default::default()
        };
        let mut decoder = Decoder::load(&settings, DEFAULT_LOCK_IN_SECS).unwrap();
        let total = 60 * RATE;
        let mut committed = 0;
        let mut largest_gap = 0;
        while committed < total {
            let available = (decoder.next_start(committed) + INSTANT_BATCH).min(total);
            let (start, end, force) = decoder.plan(committed, available, Some(total)).unwrap();
            let span = AudioSpan::new(start, vec![0.0; (end - start) as usize]).unwrap();
            if let Some((through, text)) = decoder.transcribe(&span, force, committed).unwrap() {
                assert!(text.is_empty());
                largest_gap = largest_gap.max(through - committed);
                committed = through;
            }
        }
        assert_eq!(committed, total);
        assert!(largest_gap <= INSTANT_ROLLOVER);
    }

    #[test]
    #[ignore = "requires explicit neutral synthesized WAV and installed Vosk assets"]
    fn native_spoken_rollover_cost_is_measured_against_identical_cutoffs() {
        let fixture = std::env::var_os("PHORMINX_SPOKEN_ROLLOVER_WAV").unwrap();
        let mut clip = phorminx_audio::read_wav(&PathBuf::from(fixture)).unwrap();
        clip.samples.truncate(35 * RATE as usize);
        let settings = RecognitionSettings {
            mode: RecognitionMode::Instant,
            instant_runtime_path: std::env::var_os("PHORMINX_VOSK_RUNTIME").unwrap().into(),
            instant_model_path: std::env::var_os("PHORMINX_VOSK_MODEL").unwrap().into(),
            language: "en".into(),
            ..Default::default()
        };
        let decode = |disable_periodic_rollover: bool| {
            let mut decoder = Decoder::load(&settings, DEFAULT_LOCK_IN_SECS).unwrap();
            let total = clip.samples.len() as u64;
            let mut cutoffs = VecDeque::from([50_721, 179_683, 478_551, total]);
            let mut committed = 0;
            let mut available = 0;
            let mut transcript = String::new();
            let mut iterations = 0;
            while let Some(boundary) = cutoffs.front().copied() {
                iterations += 1;
                assert!(iterations < 3000, "decoder failed to advance");
                available = (available + INSTANT_BATCH).min(total);
                if let Some((start, end, force)) =
                    decoder.plan(committed, available, Some(boundary))
                {
                    if disable_periodic_rollover
                        && let Decoder::Instant { rollover_at, .. } = &mut decoder
                    {
                        *rollover_at = u64::MAX;
                    }
                    let span =
                        AudioSpan::new(start, clip.samples[start as usize..end as usize].to_vec())
                            .unwrap();
                    if let Some((through, text)) =
                        decoder.transcribe(&span, force, committed).unwrap()
                    {
                        assert!(through > committed && through <= boundary);
                        committed = through;
                        transcript = join_text(&transcript, &text);
                    }
                }
                if decoder.next_start(committed) == boundary && committed < boundary {
                    let text = decoder.flush_instant(boundary).unwrap().unwrap();
                    transcript = join_text(&transcript, &text);
                    committed = boundary;
                }
                if committed == boundary {
                    cutoffs.pop_front();
                }
            }
            assert_eq!(committed, total);
            transcript
        };
        let baseline = decode(true);
        let fast = decode(false);
        let expected = normalized_words(&baseline);
        let actual = normalized_words(&fast);
        assert!(!expected.is_empty());
        let edits = word_distance(&expected, &actual);
        let variation = edits as f64 / expected.len() as f64;
        eprintln!(
            "same-cutoff Vosk rollover penalty: {edits} edits / {} words = {variation:.4}",
            expected.len()
        );
        assert!(
            variation <= 0.05,
            "shorter rollover changed too many words: {variation:.3}"
        );
    }

    #[test]
    fn cutoff_forces_short_accurate_tail_without_reading_future_audio() {
        assert_eq!(
            plan_range(100, 90_000, Some(350), false),
            Some((100, 350, true))
        );
    }
    #[test]
    fn ordinary_accurate_window_waits_for_context_and_bounds_inference() {
        assert_eq!(plan_range(0, MIN_ACCURATE - 1, None, false), None);
        assert_eq!(
            plan_range(0, 900 * RATE, None, false),
            Some((0, MAX_ACCURATE, true))
        );
    }

    #[test]
    fn accurate_tail_does_not_redecode_on_each_ui_poll_but_cutoff_bypasses_wait() {
        assert!(!should_attempt_accurate(5 * RATE, false, 5 * RATE));
        assert!(!should_attempt_accurate(
            5 * RATE + RATE / 4,
            false,
            5 * RATE
        ));
        assert!(should_attempt_accurate(7 * RATE, false, 5 * RATE));
        assert!(should_attempt_accurate(5 * RATE + 1, true, 5 * RATE));
    }
    #[test]
    fn instant_accepts_short_batches_and_seals_only_at_exact_cutoff() {
        assert_eq!(
            plan_range(0, RATE, Some(RATE - 1), true),
            Some((0, INSTANT_BATCH, false))
        );
        assert_eq!(
            plan_range(RATE - 2, RATE, Some(RATE - 1), true),
            Some((RATE - 2, RATE - 1, true))
        );
    }
    #[test]
    fn empty_or_already_covered_cutoff_never_duplicates_audio() {
        assert_eq!(plan_range(20, 50, Some(20), false), None);
        assert_eq!(plan_range(20, 20, None, true), None);
    }
    #[test]
    fn mute_timeline_masks_only_owned_source_intervals_even_after_unmute() {
        let mut mute = MuteTimeline::default();
        mute.set(4, true).unwrap();
        mute.set(8, false).unwrap();
        let span = AudioSpan::new(0, vec![0.5; 12]).unwrap();
        let masked = mute.mask(span).unwrap();
        assert_eq!(&masked.samples()[..4], &[0.5; 4]);
        assert_eq!(&masked.samples()[4..8], &[0.0; 4]);
        assert_eq!(&masked.samples()[8..], &[0.5; 4]);
        assert_eq!(masked.range(), SampleRange::new(0, 12).unwrap());
        mute.prune(6);
        let delayed = mute.mask(AudioSpan::new(6, vec![0.5; 6]).unwrap()).unwrap();
        assert_eq!(&delayed.samples()[..2], &[0.0; 2]);
        assert_eq!(&delayed.samples()[2..], &[0.5; 4]);
    }
    #[test]
    fn mute_repeated_at_same_capture_frontier_coalesces() {
        let mut mute = MuteTimeline::default();
        for value in [true, false, true, false] {
            mute.set(10, value).unwrap();
        }
        assert!(mute.changes.len() <= 1);
        assert_eq!(
            mute.mask(AudioSpan::new(0, vec![0.5; 20]).unwrap())
                .unwrap()
                .samples(),
            &[0.5; 20]
        );
    }
    #[test]
    fn simulated_hours_of_cutoffs_have_exact_contiguous_coverage() {
        for instant in [true, false] {
            let mut frontier = 0;
            for cutoff in (1..=2000).map(|i| i * 37_123) {
                while let Some((start, end, _)) =
                    plan_range(frontier, cutoff + RATE, Some(cutoff), instant)
                {
                    assert_eq!(start, frontier);
                    assert!(end <= cutoff && end > start);
                    frontier = end;
                }
                assert_eq!(frontier, cutoff);
            }
        }
    }
    #[test]
    fn stop_before_ready_is_idempotent_and_rejects_cutoffs() {
        let (_, events) = mpsc::channel();
        let service = SingleAudioService {
            source: MeetingAudioSource::SystemAudio,
            control: Arc::new(Mutex::new(Control::default())),
            events,
        };
        assert!(service.request_cutoff(1).is_err());
        service.stop().unwrap();
        service.stop().unwrap();
        assert!(service.request_cutoff(2).is_err());
        assert_eq!(service.control.lock().unwrap().stop_at, Some(0));
    }

    #[test]
    fn provisional_updates_coalesce_and_finalized_events_are_delivered_first() {
        let (sender, events) = mpsc::channel();
        let service = SingleAudioService {
            source: MeetingAudioSource::SystemAudio,
            control: Arc::new(Mutex::new(Control::default())),
            events,
        };
        for i in 0..10_000 {
            service.control.lock().unwrap().partial = Some((80, format!("preview {i}")));
        }
        sender
            .send(MeetingAudioEvent::Segment {
                start_sample: 0,
                end_sample: 80,
                text: "final".into(),
            })
            .unwrap();
        assert!(matches!(
            service.try_recv(),
            Some(MeetingAudioEvent::Segment { .. })
        ));
        assert_eq!(
            service.try_recv(),
            Some(MeetingAudioEvent::Partial {
                start_sample: 80,
                text: "preview 9999".into()
            })
        );
        assert!(service.try_recv().is_none());
    }
    #[test]
    fn joining_text_preserves_real_repetitions_and_handles_silence() {
        assert_eq!(join_text("yes", "yes"), "yes yes");
        assert_eq!(join_text("", " "), "");
        assert_eq!(join_text(" first ", " next "), "first next");
    }

    #[test]
    fn failed_model_start_reports_error_without_opening_capture_or_exposing_paths() {
        let directory = tempfile::tempdir().unwrap();
        let scratch = directory.path().join("must-not-open-audio-storage");
        let settings = RecognitionSettings {
            model_path: directory.path().join("private-meeting-model-missing.bin"),
            mode: RecognitionMode::Accurate,
            ..Default::default()
        };
        let service = SingleAudioService::start(
            settings,
            MeetingAudioSource::SystemAudio,
            None,
            scratch.clone(),
            DEFAULT_LOCK_IN_SECS,
            None,
        )
        .unwrap();
        let event = service.events.recv_timeout(Duration::from_secs(5)).unwrap();
        let MeetingAudioEvent::Error { message } = event else {
            panic!("failed model must not emit Ready");
        };
        assert!(!message.contains("private-meeting"));
        assert!(!scratch.exists());
        assert!(service.request_cutoff(1).is_err());
        service.stop().unwrap();
    }

    /// Real recognizers, but only an explicitly supplied synthesized fixture:
    /// this test never opens an audio device or reads personal recordings.
    fn native_fixture(mode: RecognitionMode) {
        let fixture = std::env::var_os("PHORMINX_SPOKEN_ROLLOVER_WAV")
            .expect("set the synthesized speech fixture path");
        let mut clip = phorminx_audio::read_wav(&PathBuf::from(fixture)).unwrap();
        clip.samples.truncate(35 * RATE as usize);
        assert!(
            clip.samples.len() > 30 * RATE as usize,
            "fixture must contain at least thirty seconds of synthetic speech"
        );
        let settings = RecognitionSettings {
            mode,
            instant_runtime_path: std::env::var_os("PHORMINX_VOSK_RUNTIME")
                .map(PathBuf::from)
                .unwrap_or_default(),
            instant_model_path: std::env::var_os("PHORMINX_VOSK_MODEL")
                .map(PathBuf::from)
                .unwrap_or_default(),
            model_path: std::env::var_os("PHORMINX_WHISPER_MODEL")
                .map(PathBuf::from)
                .unwrap_or_default(),
            accurate_backend: if std::env::var_os("PHORMINX_MEETING_TEST_VULKAN").is_some() {
                AccurateBackendPreference::Vulkan
            } else {
                AccurateBackendPreference::Cpu
            },
            ..Default::default()
        };
        let started = std::time::Instant::now();
        let mut decoder = Decoder::load(&settings, DEFAULT_LOCK_IN_SECS).unwrap();
        let total = clip.samples.len() as u64;
        let mut cutoffs = VecDeque::from([50_721, 179_683, 478_551, total]);
        let mut committed = 0;
        let mut available = 0;
        let mut transcript = String::new();
        let mut segments = 0;
        let mut iterations = 0;
        let mut nonempty_previews = 0;
        while let Some(boundary) = cutoffs.front().copied() {
            iterations += 1;
            assert!(iterations < 2000, "recognition stopped making progress");
            available = (available + RATE / 4).min(total);
            if let Some((start, end, force)) = decoder.plan(committed, available, Some(boundary)) {
                let span =
                    AudioSpan::new(start, clip.samples[start as usize..end as usize].to_vec())
                        .unwrap();
                if let Some((end, text)) = decoder.transcribe(&span, force, committed).unwrap() {
                    assert!(end > committed && end <= boundary);
                    committed = end;
                    transcript = join_text(&transcript, &text);
                    segments += 1;
                }
            }
            if decoder.next_start(committed) == boundary && committed < boundary {
                let text = decoder
                    .flush_instant(boundary)
                    .unwrap()
                    .expect("Instant pending endpoint");
                transcript = join_text(&transcript, &text);
                committed = boundary;
            }
            if committed == boundary {
                cutoffs.pop_front();
            }
            if let Some((start, text)) = decoder.partial(committed) {
                assert!(start >= committed);
                if !text.is_empty() {
                    nonempty_previews += 1;
                }
            }
        }
        assert_eq!(committed, total);
        assert!(segments >= 4);
        assert!(
            nonempty_previews > 0,
            "live recognition must provide provisional text before finalization"
        );
        assert!(
            transcript.split_whitespace().count() > 50,
            "synthetic speech did not produce a substantial transcript"
        );
        eprintln!(
            "meeting mode={mode:?} backend={} processing_ms={} sample_coverage={committed} segments={segments} words={} exact_cutoffs=4",
            if mode == RecognitionMode::Instant {
                "Vosk CPU".to_owned()
            } else {
                format!("{:?}", settings.accurate_backend)
            },
            started.elapsed().as_millis(),
            transcript.split_whitespace().count()
        );
        // A full-audio baseline is not human ground truth, but it catches text
        // dropped or repeated specifically by meeting chunk/cutoff orchestration.
        drop(decoder);
        let mut baseline_decoder = Decoder::load(&settings, DEFAULT_LOCK_IN_SECS).unwrap();
        let baseline_span = AudioSpan::new(0, clip.samples).unwrap();
        let (_, baseline) = baseline_decoder
            .transcribe(&baseline_span, true, 0)
            .unwrap()
            .unwrap();
        let reference = normalized_words(&baseline);
        let candidate = normalized_words(&transcript);
        if reference.iter().any(|word| word == "train") {
            assert!(
                candidate.iter().any(|word| word == "train"),
                "a baseline-recognized opening word was lost at a meeting cutoff"
            );
        }
        let edits = word_distance(&reference, &candidate);
        assert!(!reference.is_empty());
        let variation = edits as f64 / reference.len() as f64;
        eprintln!(
            "meeting mode={mode:?} baseline_words={} word_edits={edits} baseline_variation={variation:.4}",
            reference.len()
        );
        assert!(
            variation <= 0.15,
            "cutoff transcript differs excessively from full-audio baseline: {variation:.3}"
        );
    }

    fn normalized_words(text: &str) -> Vec<String> {
        text.split_whitespace()
            .map(|word| {
                word.chars()
                    .filter(|c| c.is_alphanumeric())
                    .collect::<String>()
                    .to_lowercase()
            })
            .filter(|word| !word.is_empty())
            .collect()
    }

    fn word_distance(reference: &[String], candidate: &[String]) -> usize {
        let mut previous = (0..=candidate.len()).collect::<Vec<_>>();
        for (row, expected) in reference.iter().enumerate() {
            let mut current = vec![row + 1; candidate.len() + 1];
            for (column, actual) in candidate.iter().enumerate() {
                current[column + 1] = (previous[column] + usize::from(expected != actual))
                    .min(previous[column + 1] + 1)
                    .min(current[column] + 1);
            }
            previous = current;
        }
        previous[candidate.len()]
    }

    #[test]
    fn native_quality_metric_detects_inserted_deleted_and_repeated_words() {
        let reference = normalized_words("One, two three.");
        assert_eq!(
            word_distance(&reference, &normalized_words("one two three")),
            0
        );
        assert_eq!(word_distance(&reference, &normalized_words("one three")), 1);
        assert_eq!(
            word_distance(&reference, &normalized_words("one two two three")),
            1
        );
        assert_eq!(
            word_distance(&reference, &normalized_words("one four three")),
            1
        );
    }

    #[test]
    #[ignore = "requires explicit neutral synthesized WAV and installed Vosk assets"]
    fn native_meeting_instant_cutoffs_and_rollover() {
        native_fixture(RecognitionMode::Instant);
    }

    #[test]
    #[ignore = "requires explicit neutral synthesized WAV and installed Whisper model"]
    fn native_meeting_accurate_cutoffs_and_tail() {
        native_fixture(RecognitionMode::Accurate);
    }
}
