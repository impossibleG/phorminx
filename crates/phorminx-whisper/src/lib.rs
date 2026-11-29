//! Local whisper.cpp-backed speech recognition.

use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use phorminx_core::{AudioClip, SpeechRecognizer, Transcript, TranscriptionOptions};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperVadContext,
    WhisperVadContextParams,
};

pub struct WhisperRecognizer {
    context: WhisperContext,
    model_load_time: Duration,
    requested: WhisperBackendPreference,
    backend: WhisperBackend,
    device_name: Option<String>,
    fallback_from: Option<WhisperBackend>,
    vocabulary: RwLock<Option<String>>,
    speech_detector: Mutex<Option<WhisperVadContext>>,
}

/// Silero speech probability (per 32 ms frame) that counts as speech. Lower
/// than Silero's usual 0.5 so soft or distant speech is not skipped.
const SPEECH_PROBABILITY: f32 = 0.35;
/// Consecutive speech frames (about 100 ms) needed before Whisper runs.
const MIN_SPEECH_FRAMES: usize = 3;

/// True when `probabilities` hold a run of at least `MIN_SPEECH_FRAMES`
/// frames at or above `SPEECH_PROBABILITY`.
fn contains_speech(probabilities: &[f32]) -> bool {
    let mut run = 0;
    for &probability in probabilities {
        if probability >= SPEECH_PROBABILITY {
            run += 1;
            if run >= MIN_SPEECH_FRAMES {
                return true;
            }
        } else {
            run = 0;
        }
    }
    false
}

/// Longest vocabulary hint, in characters. Whisper keeps at most half of its
/// 448-token context for the prompt; this stays well inside that.
const MAX_VOCABULARY_HINT_CHARS: usize = 400;

/// Builds the decoder hint for words the user taught Phorminx, e.g.
/// "Glossary: Phorminx, Ollama, Qwen." Returns None when there is nothing to
/// hint. Order is kept, duplicates (ignoring case) and blank words dropped,
/// and the list is cut at a word boundary to bound the prompt.
pub fn vocabulary_hint<'a>(words: impl IntoIterator<Item = &'a str>) -> Option<String> {
    let mut seen = Vec::<String>::new();
    let mut hint = String::from("Glossary:");
    for word in words {
        let word = word.trim();
        if word.is_empty() || word.chars().any(char::is_control) {
            continue;
        }
        let folded = word.to_lowercase();
        if seen.contains(&folded) {
            continue;
        }
        let separator = if seen.is_empty() { " " } else { ", " };
        if hint.len() + separator.len() + word.len() + 1 > MAX_VOCABULARY_HINT_CHARS {
            break;
        }
        hint.push_str(separator);
        hint.push_str(word);
        seen.push(folded);
    }
    if seen.is_empty() {
        return None;
    }
    hint.push('.');
    Some(hint)
}

/// True when decoded text only repeats the hint, which Whisper can do on
/// silence: it names the glossary, or is two or more words that all come from
/// the hint. A lone spoken hint word ("Phorminx") is real speech and is kept.
fn echoes_hint(text: &str, hint: &str) -> bool {
    let words = |value: &str| {
        value
            .split(|character: char| !character.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_lowercase)
            .collect::<Vec<_>>()
    };
    let spoken = words(text);
    if spoken.iter().any(|word| word == "glossary") {
        return true;
    }
    let hinted = words(hint);
    spoken.len() >= 2 && spoken.iter().all(|word| hinted.contains(word))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WhisperBackendPreference {
    #[default]
    Auto,
    Vulkan,
    Cpu,
}

impl WhisperBackendPreference {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Vulkan => "vulkan",
            Self::Cpu => "cpu",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WhisperBackend {
    Cpu,
    Vulkan,
}

impl WhisperBackend {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cpu => "cpu",
            Self::Vulkan => "vulkan",
        }
    }
}

/// Reports the backend/device that a new resident recognizer would select.
/// Model readiness still requires a successful `load_with_backend` call.
pub fn probe_backend(
    preference: WhisperBackendPreference,
) -> Result<(WhisperBackend, Option<String>), WhisperError> {
    select_backend(preference)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WhisperReadiness {
    pub requested: WhisperBackendPreference,
    pub backend: WhisperBackend,
    pub device_name: Option<String>,
    /// The initially selected backend when Auto recovered by loading a CPU
    /// context. Explicit Vulkan never silently falls back.
    pub fallback_from: Option<WhisperBackend>,
    pub model_load_time: Duration,
}

#[derive(Clone, Debug)]
pub struct TimedSegment {
    pub text: String,
    pub start: Duration,
    pub end: Duration,
}

#[derive(Clone, Debug)]
pub struct DetailedTranscript {
    pub transcript: Transcript,
    pub segments: Vec<TimedSegment>,
}

impl SpeechRecognizer for WhisperRecognizer {
    type Error = WhisperError;

    fn load(model_path: &Path) -> Result<Self, Self::Error> {
        Self::load_with_backend(model_path, WhisperBackendPreference::Auto)
    }

    fn transcribe(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions<'_>,
    ) -> Result<Transcript, Self::Error> {
        self.transcribe_detailed(clip, options, None, None)
            .map(|detailed| detailed.transcript)
    }
}

impl WhisperRecognizer {
    pub fn load_with_backend(
        model_path: &Path,
        preference: WhisperBackendPreference,
    ) -> Result<Self, WhisperError> {
        if !model_path.is_file() {
            return Err(WhisperError::ModelNotFound(model_path.to_path_buf()));
        }

        let started = Instant::now();
        let (backend, device_name) = select_backend(preference)?;
        let model_path_text = model_path
            .to_str()
            .ok_or_else(|| WhisperError::NonUtf8ModelPath(model_path.to_path_buf()))?;
        let first = load_context(model_path_text, backend);
        let (context, active_backend, active_device, fallback_from) = match first {
            Ok(context) => (context, backend, device_name, None),
            Err(_error) if should_retry_cpu(preference, backend) => {
                // Auto promises availability, not GPU-or-fail. A device may
                // enumerate successfully while context/model initialization
                // still fails, so retry with an independently created CPU
                // context. The readiness result exposes this recovery.
                (
                    load_context(model_path_text, WhisperBackend::Cpu)?,
                    WhisperBackend::Cpu,
                    None,
                    Some(WhisperBackend::Vulkan),
                )
            }
            Err(error) => return Err(error),
        };

        Ok(Self {
            context,
            model_load_time: started.elapsed(),
            backend: active_backend,
            device_name: active_device,
            requested: preference,
            fallback_from,
            vocabulary: RwLock::new(None),
            speech_detector: Mutex::new(None),
        })
    }

    /// Loads (or with None removes) the Silero speech detector. While loaded,
    /// audio without speech returns an empty result without running Whisper,
    /// which removes words Whisper invents in silence or noise. Any detector
    /// failure falls back to running Whisper as before.
    pub fn set_speech_detector(&self, model_path: Option<&Path>) -> Result<(), WhisperError> {
        let detector = match model_path {
            Some(path) => {
                let path_text = path
                    .to_str()
                    .ok_or_else(|| WhisperError::NonUtf8ModelPath(path.to_path_buf()))?;
                let mut parameters = WhisperVadContextParams::new();
                parameters.set_n_threads(2);
                parameters.set_use_gpu(false);
                Some(WhisperVadContext::new(path_text, parameters)?)
            }
            None => None,
        };
        if let Ok(mut current) = self.speech_detector.lock() {
            *current = detector;
        }
        Ok(())
    }

    /// None without a detector or when it fails; otherwise whether `samples`
    /// (16 kHz mono) contain speech.
    fn detect_speech(&self, samples: &[f32]) -> Option<bool> {
        let mut detector = self.speech_detector.lock().ok()?;
        let detector = detector.as_mut()?;
        detector.detect_speech(samples).ok()?;
        Some(contains_speech(detector.probabilities()))
    }

    /// Sets the words Whisper should expect (see `vocabulary_hint`). The hint
    /// applies to every later call that passes no explicit initial prompt.
    pub fn set_vocabulary_hint(&self, hint: Option<String>) {
        if let Ok(mut vocabulary) = self.vocabulary.write() {
            *vocabulary = hint;
        }
    }

    pub fn readiness(&self) -> WhisperReadiness {
        WhisperReadiness {
            requested: self.requested,
            backend: self.backend,
            device_name: self.device_name.clone(),
            fallback_from: self.fallback_from,
            model_load_time: self.model_load_time,
        }
    }

    /// Runs Whisper with segment timestamps, bounded decoder context, and an
    /// optional cooperative abort flag. A supplied prompt influences decoding
    /// and may be reproduced by the model; pass None for independent windows.
    pub fn transcribe_detailed(
        &self,
        clip: &AudioClip,
        options: &TranscriptionOptions<'_>,
        initial_prompt: Option<&str>,
        abort: Option<&Arc<AtomicBool>>,
    ) -> Result<DetailedTranscript, WhisperError> {
        if clip.sample_rate != 16_000 {
            return Err(WhisperError::WrongSampleRate(clip.sample_rate));
        }
        if clip.samples.is_empty() {
            return Err(WhisperError::EmptyAudio);
        }

        let mut parameters = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
        parameters.set_language(options.language);
        parameters.set_translate(false);
        parameters.set_no_context(initial_prompt.is_none());
        parameters.set_no_timestamps(false);
        parameters.set_print_progress(false);
        parameters.set_print_realtime(false);
        parameters.set_print_special(false);
        let threads = options.thread_count.unwrap_or_else(default_thread_count);
        parameters.set_n_threads(threads as i32);
        if let Some(audio_context) = options.audio_context {
            parameters.set_audio_ctx(audio_context as i32);
        }
        let vocabulary = match initial_prompt {
            Some(_) => None,
            None => self
                .vocabulary
                .read()
                .ok()
                .and_then(|vocabulary| vocabulary.clone()),
        };
        if let Some(prompt) = initial_prompt
            .or(vocabulary.as_deref())
            .filter(|prompt| !prompt.is_empty())
        {
            parameters.set_initial_prompt(prompt);
            parameters.set_n_max_text_ctx(128);
        }
        if let Some(abort) = abort {
            // SAFETY: `state.full` is synchronous, `abort` owns the AtomicBool
            // for the complete call, and the callback only performs an atomic
            // read through that stable Arc allocation.
            unsafe {
                parameters.set_abort_callback(Some(whisper_abort_callback));
                parameters
                    .set_abort_callback_user_data(Arc::as_ptr(abort).cast_mut().cast::<c_void>());
            }
        }

        let started = Instant::now();
        if self.detect_speech(&clip.samples) == Some(false) {
            return Ok(DetailedTranscript {
                transcript: Transcript {
                    text: String::new(),
                    backend: self.backend.as_str(),
                    model_load_time: self.model_load_time,
                    inference_time: started.elapsed(),
                    audio_duration: clip.duration(),
                },
                segments: Vec::new(),
            });
        }
        let mut state = self.context.create_state()?;
        let recognition = state.full(parameters, &clip.samples);
        if abort.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(WhisperError::Aborted);
        }
        recognition?;
        let segments = state
            .as_iter()
            .map(|segment| TimedSegment {
                text: segment.to_string(),
                start: centiseconds(segment.start_timestamp()),
                end: centiseconds(segment.end_timestamp()),
            })
            .filter(|segment| {
                !vocabulary
                    .as_deref()
                    .is_some_and(|hint| echoes_hint(&segment.text, hint))
            })
            .collect::<Vec<_>>();
        let text = segments
            .iter()
            .map(|segment| segment.text.as_str())
            .collect::<String>()
            .trim()
            .to_owned();

        Ok(DetailedTranscript {
            transcript: Transcript {
                text,
                backend: self.backend.as_str(),
                model_load_time: self.model_load_time,
                inference_time: started.elapsed(),
                audio_duration: clip.duration(),
            },
            segments,
        })
    }
}

fn should_retry_cpu(preference: WhisperBackendPreference, selected: WhisperBackend) -> bool {
    preference == WhisperBackendPreference::Auto && selected == WhisperBackend::Vulkan
}

fn load_context(model_path: &str, backend: WhisperBackend) -> Result<WhisperContext, WhisperError> {
    let mut parameters = WhisperContextParameters::default();
    parameters.use_gpu(backend == WhisperBackend::Vulkan);
    Ok(WhisperContext::new_with_params(model_path, parameters)?)
}

unsafe extern "C" fn whisper_abort_callback(user_data: *mut c_void) -> bool {
    if user_data.is_null() {
        return false;
    }
    // SAFETY: the caller installs a pointer from a live Arc<AtomicBool> and
    // keeps that Arc alive until the synchronous Whisper call returns.
    unsafe { &*user_data.cast::<AtomicBool>() }.load(Ordering::Acquire)
}

fn centiseconds(value: i64) -> Duration {
    Duration::from_millis(value.max(0) as u64 * 10)
}

#[cfg(feature = "vulkan")]
fn select_backend(
    preference: WhisperBackendPreference,
) -> Result<(WhisperBackend, Option<String>), WhisperError> {
    if preference == WhisperBackendPreference::Cpu {
        return Ok((WhisperBackend::Cpu, None));
    }
    let device = whisper_rs::vulkan::list_devices().into_iter().next();
    match (preference, device) {
        (_, Some(device)) => Ok((WhisperBackend::Vulkan, Some(device.name))),
        (WhisperBackendPreference::Vulkan, None) => Err(WhisperError::VulkanDeviceUnavailable),
        (WhisperBackendPreference::Auto, None) => Ok((WhisperBackend::Cpu, None)),
        (WhisperBackendPreference::Cpu, _) => unreachable!(),
    }
}

#[cfg(not(feature = "vulkan"))]
fn select_backend(
    preference: WhisperBackendPreference,
) -> Result<(WhisperBackend, Option<String>), WhisperError> {
    match preference {
        WhisperBackendPreference::Vulkan => Err(WhisperError::VulkanNotCompiled),
        WhisperBackendPreference::Auto | WhisperBackendPreference::Cpu => {
            Ok((WhisperBackend::Cpu, None))
        }
    }
}

fn default_thread_count() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get().min(8))
        .unwrap_or(4)
}

#[derive(Debug, thiserror::Error)]
pub enum WhisperError {
    #[error("Whisper model was not found: {0}")]
    ModelNotFound(std::path::PathBuf),
    #[error("Whisper model path is not valid Unicode: {0}")]
    NonUtf8ModelPath(std::path::PathBuf),
    #[error("Whisper requires 16 kHz audio, received {0} Hz")]
    WrongSampleRate(u32),
    #[error("cannot transcribe an empty audio clip")]
    EmptyAudio,
    #[error("Whisper transcription was aborted")]
    Aborted,
    #[error("Vulkan was requested but this Phorminx build does not include it")]
    VulkanNotCompiled,
    #[error("Vulkan was requested but whisper.cpp found no compatible device")]
    VulkanDeviceUnavailable,
    #[error(transparent)]
    Backend(#[from] whisper_rs::WhisperError),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vocabulary_hint_lists_unique_words_in_order() {
        assert_eq!(
            vocabulary_hint(["Phorminx", " Ollama ", "phorminx", "", "Qwen"]).as_deref(),
            Some("Glossary: Phorminx, Ollama, Qwen.")
        );
        assert_eq!(vocabulary_hint(["  ", "\n"]), None);
        let long = vocabulary_hint((0..500).map(|_| "word").chain(["unique"])).unwrap();
        assert_eq!(long, "Glossary: word, unique.");
        let many = (0..200)
            .map(|index| format!("term{index}"))
            .collect::<Vec<_>>();
        let bounded = vocabulary_hint(many.iter().map(String::as_str)).unwrap();
        assert!(bounded.len() <= MAX_VOCABULARY_HINT_CHARS);
        assert!(bounded.ends_with('.'));
    }

    #[test]
    fn speech_needs_a_short_run_of_confident_frames() {
        assert!(!contains_speech(&[]));
        assert!(!contains_speech(&[0.9, 0.1, 0.9, 0.1, 0.9]));
        assert!(!contains_speech(&[0.34; 50]));
        assert!(contains_speech(&[0.0, 0.4, 0.5, 0.35, 0.0]));
    }

    #[test]
    fn only_prompt_echoes_are_dropped() {
        let hint = "Glossary: Phorminx, Ollama, Qwen.";
        assert!(echoes_hint(" Phorminx, Ollama, Qwen.", hint));
        assert!(echoes_hint(" Glossary.", hint));
        assert!(!echoes_hint(" Phorminx.", hint));
        assert!(!echoes_hint(" Open Phorminx and Ollama.", hint));
        assert!(!echoes_hint("", hint));
    }

    #[test]
    fn explicit_cpu_never_claims_a_gpu() {
        assert_eq!(
            select_backend(WhisperBackendPreference::Cpu).unwrap(),
            (WhisperBackend::Cpu, None)
        );
    }

    #[test]
    fn only_auto_retries_cpu_after_a_selected_vulkan_context_fails() {
        assert!(should_retry_cpu(
            WhisperBackendPreference::Auto,
            WhisperBackend::Vulkan
        ));
        assert!(!should_retry_cpu(
            WhisperBackendPreference::Vulkan,
            WhisperBackend::Vulkan
        ));
        assert!(!should_retry_cpu(
            WhisperBackendPreference::Auto,
            WhisperBackend::Cpu
        ));
    }

    #[cfg(not(feature = "vulkan"))]
    #[test]
    fn explicit_vulkan_fails_in_a_cpu_only_binary() {
        assert!(matches!(
            select_backend(WhisperBackendPreference::Vulkan),
            Err(WhisperError::VulkanNotCompiled)
        ));
    }
}
