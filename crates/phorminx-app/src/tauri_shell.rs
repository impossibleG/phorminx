//! Opt-in Tauri shell adapter for the existing dictation runtime. This keeps
//! hotkeys, tray, and speech workers in their established host process while
//! the replacement presentation is being brought to parity.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

use phorminx_audio::input_devices;
use phorminx_ollama::{ClientTimeouts, OllamaClient, OllamaEndpoint};
use phorminx_persistence::{CasePolicy, FormattingStyle, InsertionPreference};
use phorminx_ui::workspace::WorkspaceEvent;
use phorminx_whisper::WhisperReadiness;
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewUrl, WebviewWindowBuilder};

use crate::feedback::{FeedbackPanel, FeedbackView};
use crate::library_search::{LibrarySearchConfig, LibrarySearchWorker, embedding_identity};
use crate::product_shell::{ProductShellControl, ProductShellEvent};
use crate::review::ReviewPanel;
use crate::settings::{
    AccurateBackendPreference, AccurateModelVariant, AppearancePreference, FormattingStrength,
    HistoryRetention, OllamaLifecycle, OllamaModelIdentity, RecognitionMode, RecordingMode,
    SettingsStore,
};
use crate::setup_center::{BenchmarkUnavailable, SetupCenter};
use crate::tauri_contract::{AppView, LibrarySearchView, ProfileDetailView, SetupView};
use crate::tauri_investigations::InvestigationTauriState;
use crate::tauri_meetings::{MeetingTauriState, open_companion};
use crate::tauri_messaging::MessagingHost;
use crate::update_center::{UpdateCenter, UpdateView};
use crate::ui_bridge::{
    DEFAULT_HISTORY_LIMIT, UiBridge, UiCommand, UiCommandOutcome, UiEffect, UiHistoryVariant,
    UiLexiconDraft, UiProfileDraft, UiReadinessSnapshot, UiReadinessState, UiRoute,
    UiRuntimeStatus, UiVoskProbe,
};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostView {
    route: String,
    runtime_status: String,
    notice: String,
}

struct HostState {
    bridge: Mutex<UiBridge>,
    store: SettingsStore,
    readiness: Mutex<UiReadinessSnapshot>,
    setup: Mutex<Option<SetupCenter>>,
    updates: Mutex<UpdateCenter>,
    bootstrap: Mutex<BootstrapCenter>,
    bootstrap_allowed: bool,
    feedback: Mutex<FeedbackPanel>,
    library: Mutex<Option<LibrarySearchWorker>>,
    library_generation: AtomicU64,
    route: Mutex<UiRoute>,
    /// A Whisper model the Models page is installing without selecting it.
    install_only: Mutex<Option<AccurateModelVariant>>,
    status: Mutex<UiRuntimeStatus>,
    notice: Mutex<String>,
    review: Mutex<ReviewPanel>,
    /// A prompt another window asked the main window to open for editing.
    prompt_focus: Mutex<Option<i64>>,
    events: Sender<ProductShellEvent>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct BootstrapView {
    available: bool,
    /// Phorminx is already set up: the starter runs again as a repair.
    repair: bool,
    state: String,
    message: String,
    step: u8,
    total: u8,
}

#[derive(Deserialize)]
struct BootstrapStatus {
    state: String,
    message: String,
    step: u8,
    total: u8,
    run_id: String,
}

struct BootstrapCenter {
    child: Option<Child>,
    run_id: String,
    status_path: PathBuf,
    view: BootstrapView,
    completion_reported: bool,
}

impl BootstrapCenter {
    /// `first_run` is a new installation; otherwise the same starter runs
    /// as a repair, reinstalling only what is missing.
    fn new(status_path: PathBuf, first_run: bool) -> Self {
        Self {
            child: None,
            run_id: String::new(),
            status_path,
            view: BootstrapView {
                available: true,
                repair: !first_run,
                state: "idle".into(),
                message: if first_run {
                    "Install the recommended local starter in one guided run.".into()
                } else {
                    "Reinstall anything missing from the starter: speech recognition, GPU acceleration, Ollama and the starter models. Your settings and saved text are kept.".into()
                },
                step: 0,
                total: 6,
            },
            completion_reported: false,
        }
    }

    fn start(&mut self) -> Result<(), String> {
        if self.child.is_some() { return Err("Starter setup is already running.".into()); }
        let executable = std::env::current_exe().map_err(|_| "Could not locate Phorminx.")?;
        let script = executable.parent().ok_or("Could not locate Phorminx.")?
            .join("setup").join("Initialize-Phorminx.ps1");
        if !script.is_file() { return Err("The installed setup component is missing. Repair or reinstall Phorminx.".into()); }
        let powershell = PathBuf::from(std::env::var_os("WINDIR").ok_or("Windows directory is unavailable.")?)
            .join("System32").join("WindowsPowerShell").join("v1.0").join("powershell.exe");
        if !powershell.is_file() { return Err("Windows PowerShell is unavailable.".into()) }
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| "System clock is unavailable.")?.as_nanos();
        let run_id = format!("{}-{nonce}", std::process::id());
        let mut command = Command::new(powershell);
        command.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden",
            "-ExecutionPolicy", "Bypass", "-File"])
            .arg(script)
            .args(["-FromApp", "-HostProcessId"])
            .arg(std::process::id().to_string())
            .args(["-RunId", &run_id])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        #[cfg(windows)] {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let child = command.spawn().map_err(|_| "Could not start the local setup helper.")?;
        self.run_id = run_id;
        self.child = Some(child);
        self.completion_reported = false;
        self.view.state = "working".into();
        self.view.message = "Preparing the local starter bundle…".into();
        self.view.step = 0;
        Ok(())
    }

    fn cancel_after_step(&mut self) -> Result<(), String> {
        if self.child.is_none() { return Err("Starter setup is not running.".into()); }
        if self.view.state == "cancelling" { return Ok(()); }
        let directory = self.status_path.parent().ok_or("Setup storage is unavailable.")?;
        std::fs::create_dir_all(directory).map_err(|_| "Setup storage is unavailable.")?;
        let marker = directory.join(format!("setup-cancel-{}.flag", self.run_id));
        let file = std::fs::OpenOptions::new().create_new(true).write(true).open(marker)
            .map_err(|_| "Could not request a safe stop. Setup is still running.")?;
        file.sync_all().map_err(|_| "Could not request a safe stop. Setup is still running.")?;
        self.view.state = "cancelling".into();
        self.view.message = "Stopping after the current download or installation step…".into();
        Ok(())
    }

    fn poll(&mut self) -> Result<bool, String> {
        let Some(child) = self.child.as_mut() else { return Ok(false); };
        if let Ok(bytes) = std::fs::read(&self.status_path)
            && bytes.len() <= 4096
            && let Ok(status) = serde_json::from_slice::<BootstrapStatus>(&bytes)
            && status.run_id == self.run_id
        {
            if self.view.state != "cancelling" || status.state != "working" {
                self.view.state = status.state;
                self.view.message = status.message;
            }
            self.view.step = status.step.min(6);
            self.view.total = status.total;
        }
        match child.try_wait() {
            Ok(Some(exit)) => {
                self.child = None;
                if !exit.success() && self.view.state != "failed" && self.view.state != "cancelled" {
                    self.view.state = "failed".into();
                    self.view.message = "Starter setup stopped. Existing data was preserved; retry to reuse completed downloads.".into();
                }
                if exit.success() && self.view.state != "complete" {
                    self.view.state = "failed".into();
                    self.view.message = "Setup ended without a completion receipt. Review and retry before using the starter.".into();
                }
                if self.view.state == "complete" && !self.completion_reported {
                    self.completion_reported = true;
                    return Ok(true);
                }
            }
            Ok(None) => {}
            Err(_) => return Err("Could not inspect the setup helper.".into()),
        }
        Ok(false)
    }
}

#[tauri::command(async)]
fn host_app_snapshot(state: State<'_, HostState>) -> Result<AppView, String> {
    let mut bridge = state
        .bridge
        .lock()
        .map_err(|_| "App data is unavailable.")?;
    bridge
        .reload_settings()
        .map_err(|error| error.to_string())?;
    let readiness = state
        .readiness
        .lock()
        .map_err(|_| "Readiness is unavailable.")?
        .clone();
    let status = *state
        .status
        .lock()
        .map_err(|_| "Runtime state is unavailable.")?;
    let snapshot = bridge
        .snapshot(status, readiness, DEFAULT_HISTORY_LIMIT)
        .map_err(|error| error.to_string())?;
    Ok(AppView::from(&snapshot))
}

#[tauri::command(async)]
fn host_input_devices() -> Result<Vec<String>, String> {
    input_devices()
        .map(|devices| devices.into_iter().map(|device| device.name).collect())
        .map_err(|_| "Microphone devices could not be listed.".to_owned())
}

#[tauri::command(async)]
fn host_history_text(
    id: i64,
    variant: Option<String>,
    state: State<'_, HostState>,
) -> Result<Option<String>, String> {
    let variant = match variant.as_deref().unwrap_or("output") {
        "output" => UiHistoryVariant::Output,
        "raw" => UiHistoryVariant::Raw,
        "normalized" => UiHistoryVariant::Normalized,
        "cleaned" => UiHistoryVariant::Cleaned,
        _ => return Err("Choose an available text version.".into()),
    };
    state
        .bridge
        .lock()
        .map_err(|_| "History is unavailable.")?
        .history_text(id, variant)
        .map_err(|error| error.to_string())
}

#[tauri::command(async)]
fn host_library_search(
    query: String,
    semantic: bool,
    state: State<'_, HostState>,
) -> Result<u64, String> {
    if query.chars().count() > 1024 {
        return Err("Search is limited to 1,024 characters.".into());
    }
    let generation = state.library_generation.fetch_add(1, Ordering::AcqRel) + 1;
    let library = state.library.lock().map_err(|_| "Search is unavailable.")?;
    let worker = library
        .as_ref()
        .ok_or("Search is unavailable in this session.")?;
    worker.handle().search(generation, query, semantic);
    Ok(generation)
}

#[tauri::command(async)]
fn host_library_update(state: State<'_, HostState>) -> Result<Option<LibrarySearchView>, String> {
    let library = state.library.lock().map_err(|_| "Search is unavailable.")?;
    Ok(library
        .as_ref()
        .and_then(LibrarySearchWorker::try_recv)
        .map(Into::into))
}

#[tauri::command(async)]
fn host_select_route(route: String, state: State<'_, HostState>) -> Result<(), String> {
    let route = match route.as_str() {
        "home" => UiRoute::Home,
        "history" => UiRoute::History,
        "lexicon" => UiRoute::Lexicon,
        "profiles" => UiRoute::Profiles,
        "models" => UiRoute::Models,
        "settings" => UiRoute::Settings,
        "meetings" => UiRoute::Meetings,
        "actions" => UiRoute::Actions,
        "setup" => UiRoute::Setup,
        _ => return Err("Unknown route.".into()),
    };
    *state.route.lock().map_err(|_| "Route is unavailable.")? = route;
    Ok(())
}

#[tauri::command(async)]
fn host_save_preferences(
    theme: String,
    recording_mode: String,
    launcher_shortcut: String,
    show_live_text: Option<bool>,
    direct_shortcut: Option<String>,
    home_layout: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let home_layout = match home_layout.as_deref() {
        None => None,
        Some(value) => Some(
            crate::settings::HomeLayout::parse(value).ok_or("Choose a supported Home layout.")?,
        ),
    };
    let theme = match theme.as_str() {
        "system" => AppearancePreference::System,
        "light" => AppearancePreference::Light,
        "dark" => AppearancePreference::Dark,
        _ => return Err("Choose a supported appearance.".into()),
    };
    let recording_mode = match recording_mode.as_str() {
        "hold" => RecordingMode::Hold,
        "toggle" => RecordingMode::Toggle,
        _ => return Err("Choose a supported recording mode.".into()),
    };
    let mut bridge = state
        .bridge
        .lock()
        .map_err(|_| "Settings are unavailable.")?;
    bridge
        .reload_settings()
        .map_err(|error| error.to_string())?;
    let mut candidate = bridge.settings().clone();
    candidate.appearance.theme = theme;
    if let Some(home_layout) = home_layout {
        candidate.appearance.home = home_layout;
    }
    candidate.interaction.recording_mode = recording_mode;
    candidate.interaction.launcher_shortcut = launcher_shortcut;
    // General › Shortcuts owns the direct shortcut now; empty turns it off.
    candidate.interaction.direct_dictation_shortcut = direct_shortcut
        .map(|shortcut| shortcut.trim().to_owned())
        .filter(|shortcut| !shortcut.is_empty());
    if let Some(show_live_text) = show_live_text {
        candidate.interaction.show_live_text = show_live_text;
    }
    let readiness = state
        .readiness
        .lock()
        .map_err(|_| "Readiness is unavailable.")?
        .clone();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64;
    let outcome = bridge
        .execute(UiCommand::SaveSettings(candidate), &readiness, now_ms)
        .map_err(|error| error.to_string())?;
    state
        .events
        .send(ProductShellEvent::RuntimeReloadRequested(outcome.mutation))
        .map_err(|_| "Settings were saved, but the runtime could not be notified.".to_owned())
}

#[tauri::command(async)]
fn host_custom_instructions(state: State<'_, HostState>) -> Result<Option<String>, String> {
    Ok(state
        .bridge
        .lock()
        .map_err(|_| "Settings are unavailable.")?
        .settings()
        .formatting
        .custom_instructions
        .clone())
}

#[tauri::command(async)]
fn host_save_dictation_settings(
    mode: String,
    backend: String,
    microphone: Option<String>,
    language: String,
    minimum_rms: String,
    strength: String,
    model: Option<String>,
    lifecycle: String,
    custom_instructions: Option<String>,
    passes: Option<u8>,
    whisper: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let mode = match mode.as_str() {
        "accurate" => RecognitionMode::Accurate,
        "instant" => RecognitionMode::Instant,
        _ => return Err("Choose a supported recognition mode.".into()),
    };
    let backend = match backend.as_str() {
        "auto" => AccurateBackendPreference::Auto,
        "vulkan" => AccurateBackendPreference::Vulkan,
        "cpu" => AccurateBackendPreference::Cpu,
        _ => return Err("Choose a supported compute backend.".into()),
    };
    let strength = match strength.as_str() {
        "raw" => FormattingStrength::Raw,
        "light" => FormattingStrength::Light,
        "balanced" => FormattingStrength::Balanced,
        "strong" => FormattingStrength::Strong,
        "structured" => FormattingStrength::Structured,
        "custom" => FormattingStrength::Custom,
        _ => return Err("Choose a supported formatting strength.".into()),
    };
    let lifecycle = match lifecycle.as_str() {
        "instant" => OllamaLifecycle::Instant,
        "balanced" => OllamaLifecycle::Balanced,
        "memorysaver" => OllamaLifecycle::MemorySaver,
        _ => return Err("Choose a supported model residency.".into()),
    };
    let minimum_rms = minimum_rms
        .parse::<f32>()
        .map_err(|_| "Enter a valid minimum speech level.".to_owned())?;
    let mut candidate = state
        .bridge
        .lock()
        .map_err(|_| "Settings are unavailable.")?
        .settings()
        .clone();
    candidate.recognition.mode = mode;
    // Settings › Models › Dictation: an installed pinned Whisper model. The
    // bridge verifies the file before saving.
    if let Some(id) = whisper.filter(|id| !id.is_empty()) {
        let variant = AccurateModelVariant::from_manifest_id(&id)
            .ok_or("Choose a supported Whisper model.")?;
        let spec = crate::model::model_for_variant(variant).map_err(|error| error.to_string())?;
        let path = std::path::PathBuf::from("models").join(&spec.file_name);
        if !state.store.resolve_model_path(&path).is_file() {
            return Err(format!(
                "{} is not installed. Install it on the Models page first.",
                spec.file_name
            ));
        }
        if candidate.recognition.accurate_model != variant {
            candidate.recognition.model_path = path;
            candidate.recognition.accurate_model = variant;
        }
    }
    candidate.recognition.accurate_backend = backend;
    candidate.recognition.microphone = match microphone.filter(|name| !name.trim().is_empty()) {
        Some(name) => {
            if !host_input_devices()?.contains(&name) {
                return Err("Choose an available microphone or Windows default.".into());
            }
            Some(name)
        }
        None => None,
    };
    candidate.recognition.language = language;
    candidate.recognition.minimum_rms = minimum_rms;
    candidate.formatting.strength = strength;
    if let Some(passes) = passes {
        candidate.formatting.passes = passes;
    }
    candidate.formatting.ollama_lifecycle = lifecycle;
    candidate.formatting.custom_instructions = custom_instructions;
    let selected = model.filter(|model| !model.trim().is_empty());
    if selected != candidate.formatting.ollama_model {
        let readiness = state
            .readiness
            .lock()
            .map_err(|_| "Model catalog is unavailable.")?;
        candidate.formatting.ollama_model_identity = match selected.as_ref() {
            Some(name) => {
                let installed = readiness
                    .ollama
                    .models
                    .iter()
                    .find(|item| &item.name == name)
                    .ok_or("Choose an installed local model.")?;
                Some(
                    OllamaModelIdentity::new(
                        installed
                            .digest
                            .as_deref()
                            .ok_or("The selected model has no verified digest.")?,
                        installed
                            .size_bytes
                            .ok_or("The selected model has no verified size.")?,
                    )
                    .map_err(|error| error.to_string())?,
                )
            }
            None => None,
        };
        candidate.formatting.ollama_model = selected;
    }
    state.execute(UiCommand::SaveSettings(candidate))
}

#[tauri::command(async)]
fn host_save_privacy_settings(
    retention: String,
    embedding_model: Option<String>,
    launch_at_login: bool,
    direct_shortcut: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let retention = match retention.as_str() {
        "disabled" => HistoryRetention::Disabled,
        "one-day" => HistoryRetention::OneDay,
        "seven-days" => HistoryRetention::SevenDays,
        "thirty-days" => HistoryRetention::ThirtyDays,
        "indefinite" => HistoryRetention::Indefinite,
        _ => return Err("Choose a supported history retention.".into()),
    };
    let mut candidate = state
        .bridge
        .lock()
        .map_err(|_| "Settings are unavailable.")?
        .settings()
        .clone();
    candidate.privacy.history_retention = retention;
    candidate.search.embedding_model = embedding_model;
    candidate.startup.launch_at_login = launch_at_login;
    candidate.interaction.direct_dictation_shortcut = direct_shortcut;
    state.execute(UiCommand::SaveSettings(candidate))
}

/// Settings › Models and Settings › Meetings: the live transcript's speech
/// model and what happens after Finish.
#[tauri::command(async)]
#[allow(clippy::too_many_arguments)]
fn host_save_meeting_settings(
    live_speech: String,
    final_transcript: bool,
    final_model: String,
    fix_unclear_words: bool,
    cleanup_model: String,
    keep_recording: String,
    assistant: Option<String>,
    commentary_interval_secs: Option<u32>,
    download_format: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let pinned = crate::model::pinned_models().map_err(|error| error.to_string())?;
    let known = |id: &str| pinned.iter().any(|spec| spec.id == id);
    if !(live_speech.is_empty() || live_speech == "instant" || known(&live_speech)) {
        return Err("Choose a supported speech model for meetings.".into());
    }
    if !known(&final_model) {
        return Err("Choose a supported speech model for the final transcript.".into());
    }
    let keep_recording = match keep_recording.as_str() {
        "after-final" => crate::settings::RecordingRetention::AfterFinal,
        "thirty-days" => crate::settings::RecordingRetention::ThirtyDays,
        "until-deleted" => crate::settings::RecordingRetention::UntilDeleted,
        _ => return Err("Choose how long to keep meeting recordings.".into()),
    };
    if let Some(assistant) = &assistant
        && !matches!(assistant.as_str(), "" | "claude" | "codex" | "connected")
    {
        return Err("Choose who answers in meetings.".into());
    }
    if let Some(seconds) = commentary_interval_secs
        && !(10..=120).contains(&seconds)
    {
        return Err("Choose how often commentary runs, from 10 to 120 seconds.".into());
    }
    if let Some(format) = &download_format
        && !matches!(format.as_str(), "markdown" | "text")
    {
        return Err("Choose Markdown or Plain text as the download format.".into());
    }
    let mut candidate = state
        .bridge
        .lock()
        .map_err(|_| "Settings are unavailable.")?
        .settings()
        .clone();
    let meetings = &mut candidate.meetings;
    meetings.live_speech = live_speech;
    meetings.final_transcript = final_transcript;
    meetings.final_model = final_model;
    meetings.fix_unclear_words = fix_unclear_words;
    meetings.cleanup_model = cleanup_model.trim().to_owned();
    meetings.keep_recording = keep_recording;
    if let Some(assistant) = assistant {
        meetings.assistant = assistant;
    }
    if let Some(seconds) = commentary_interval_secs {
        meetings.commentary_interval_secs = seconds;
    }
    if let Some(format) = download_format {
        meetings.download_format = format;
    }
    state.execute(UiCommand::SaveSettings(candidate))
}

impl HostState {
    fn notice(&self, message: &str) {
        if let Ok(mut notice) = self.notice.lock() {
            *notice = message.to_owned();
        }
    }

    fn execute(&self, command: UiCommand) -> Result<(), String> {
        let mut bridge = self.bridge.lock().map_err(|_| "App data is unavailable.")?;
        bridge
            .reload_settings()
            .map_err(|error| error.to_string())?;
        let readiness = self
            .readiness
            .lock()
            .map_err(|_| "Readiness is unavailable.")?
            .clone();
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        let outcome = bridge
            .execute(command, &readiness, now_ms)
            .map_err(|error| error.to_string())?;
        dispatch_settings_outcome(&self.events, outcome)?;
        self.configure_library();
        Ok(())
    }

    fn configure_library(&self) {
        let Ok(settings) = self.store.load() else {
            return;
        };
        let Ok(readiness) = self.readiness.lock() else {
            return;
        };
        let busy = self.status.lock().is_ok_and(|status| {
            matches!(
                *status,
                UiRuntimeStatus::Listening
                    | UiRuntimeStatus::Transcribing
                    | UiRuntimeStatus::Refining
            )
        });
        let Some(model) = settings.search.embedding_model.clone() else {
            if let Ok(library) = self.library.lock()
                && let Some(worker) = library.as_ref()
            {
                worker.handle().configure(LibrarySearchConfig {
                    model: None,
                    model_identity: None,
                    history_enabled: settings.privacy.history_retention
                        != HistoryRetention::Disabled,
                });
                worker.handle().set_paused(busy);
            }
            return;
        };
        let identity = readiness
            .ollama
            .models
            .iter()
            .find(|item| item.name == model)
            .and_then(|item| item.digest.as_deref())
            .map(|digest| embedding_identity(&model, digest));
        if let Ok(library) = self.library.lock()
            && let Some(worker) = library.as_ref()
        {
            worker.handle().configure(LibrarySearchConfig {
                model: Some(model),
                model_identity: identity,
                history_enabled: settings.privacy.history_retention != HistoryRetention::Disabled,
            });
            worker.handle().set_paused(busy);
        }
    }
}

fn dispatch_settings_outcome(
    events: &Sender<ProductShellEvent>,
    outcome: UiCommandOutcome,
) -> Result<(), String> {
    // A SettingsSaved reload exits the current runtime loop. Apply external
    // startup registration first, or that reload can strand the queued
    // launch-at-login effect until a later user action.
    for effect in outcome.effects {
        if let UiEffect::ApplyLaunchAtLogin(enabled) = effect {
            events
                .send(ProductShellEvent::ApplyLaunchAtLogin(enabled))
                .map_err(|_| "The preference was saved, but startup could not be updated.".to_owned())?;
        }
    }
    events
        .send(ProductShellEvent::RuntimeReloadRequested(outcome.mutation))
        .map_err(|_| "The change was saved, but the runtime could not be notified.".to_owned())
}

#[tauri::command(async)]
fn host_save_lexicon(
    id: Option<i64>,
    canonical: String,
    alias: String,
    language: Option<String>,
    app_executable: Option<String>,
    case_policy: String,
    enabled: bool,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let case_policy = match case_policy.as_str() {
        "preserve-input" => CasePolicy::PreserveInput,
        "canonical" => CasePolicy::UseCanonical,
        "lowercase" => CasePolicy::Lowercase,
        "uppercase" => CasePolicy::Uppercase,
        _ => return Err("Choose a supported case policy.".into()),
    };
    state.execute(UiCommand::SaveLexicon(UiLexiconDraft {
        id,
        canonical,
        alias,
        language,
        app_executable,
        case_policy,
        enabled,
    }))
}

#[tauri::command(async)]
fn host_delete_lexicon(id: i64, state: State<'_, HostState>) -> Result<(), String> {
    state.execute(UiCommand::DeleteLexicon(id))
}

#[tauri::command(async)]
fn host_profile_detail(
    executable: String,
    state: State<'_, HostState>,
) -> Result<Option<ProfileDetailView>, String> {
    state
        .bridge
        .lock()
        .map_err(|_| "Profiles are unavailable.")?
        .profile_detail(&executable)
        .map(|profile| profile.as_ref().map(ProfileDetailView::from))
        .map_err(|error| error.to_string())
}

#[tauri::command(async)]
fn host_save_profile(
    original_executable: Option<String>,
    executable: String,
    formatting_style: String,
    custom_instructions: Option<String>,
    language: Option<String>,
    insertion_preference: String,
    deny: bool,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let formatting_style = match formatting_style.as_str() {
        "raw" => FormattingStyle::Raw,
        "light" => FormattingStyle::Light,
        "balanced" => FormattingStyle::Balanced,
        "strong" => FormattingStyle::Strong,
        "structured" => FormattingStyle::Structured,
        "custom" => FormattingStyle::Custom,
        _ => return Err("Choose a supported formatting style.".into()),
    };
    let insertion_preference = match insertion_preference.as_str() {
        "automatic" => InsertionPreference::Automatic,
        "direct" => InsertionPreference::Direct,
        "clipboard" => InsertionPreference::Clipboard,
        _ => return Err("Choose a supported insertion preference.".into()),
    };
    state.execute(UiCommand::SaveProfile(UiProfileDraft {
        original_executable,
        executable,
        formatting_style,
        custom_instructions,
        language,
        insertion_preference,
        deny,
    }))
}

#[tauri::command(async)]
fn host_delete_profile(executable: String, state: State<'_, HostState>) -> Result<(), String> {
    state.execute(UiCommand::DeleteProfile(executable))
}

#[tauri::command(async)]
fn host_setup_snapshot(
    app: tauri::AppHandle,
    state: State<'_, HostState>,
) -> Result<SetupView, String> {
    let readiness = state
        .readiness
        .lock()
        .map_err(|_| "Readiness is unavailable.")?
        .clone();
    let mut setup = state.setup.lock().map_err(|_| "Setup is unavailable.")?;
    let center = setup
        .as_mut()
        .ok_or("Setup is unavailable in this session.")?;
    let changed = center.poll().map_err(str::to_owned)?;
    let terminal = changed && center.terminal();
    let mut view = SetupView::from(&center.snapshot(&readiness));
    view.can_start = state.bootstrap_allowed
        && readiness.microphone.state == UiReadinessState::Ready
        && (readiness.whisper.state == UiReadinessState::Ready
            || readiness.vosk.state == UiReadinessState::Ready);
    drop(setup);
    if terminal {
        let mut bridge = state
            .bridge
            .lock()
            .map_err(|_| "Settings are unavailable.")?;
        let before = bridge.settings().recognition.clone();
        bridge
            .reload_settings()
            .map_err(|error| error.to_string())?;
        if before != bridge.settings().recognition {
            let _ = state.events.send(ProductShellEvent::RuntimeReloadRequested(
                crate::ui_bridge::UiMutation::SettingsSaved,
            ));
        }
        drop(bridge);
        let _ = spawn_readiness_probe(app, None, UiVoskProbe::FullValidation);
    }
    Ok(view)
}

#[tauri::command(async)]
fn host_start_setup_action(
    id: String,
    consent_confirmed: bool,
    state: State<'_, HostState>,
) -> Result<(), String> {
    if state.bootstrap.lock().map_err(|_| "Starter setup is unavailable.")?.child.is_some() {
        return Err("Wait for the recommended starter to finish before running a repair step.".into());
    }
    let readiness = state
        .readiness
        .lock()
        .map_err(|_| "Readiness is unavailable.")?
        .clone();
    let mut setup = state.setup.lock().map_err(|_| "Setup is unavailable.")?;
    let center = setup
        .as_mut()
        .ok_or("Setup is unavailable in this session.")?;
    center.poll().map_err(str::to_owned)?;
    let snapshot = center.snapshot(&readiness);
    let action = snapshot
        .actions
        .iter()
        .find(|action| action.id == id && action.available)
        .ok_or("That setup action is not currently available.")?;
    if !action.consent.is_empty() && !consent_confirmed {
        return Err("Confirm the listed changes before starting setup.".into());
    }
    center.start(&id).map_err(str::to_owned)
}

#[tauri::command(async)]
fn host_bootstrap_snapshot(app: tauri::AppHandle, state: State<'_, HostState>) -> Result<BootstrapView, String> {
    let mut bootstrap = state.bootstrap.lock().map_err(|_| "Starter setup is unavailable.")?;
    let completed = bootstrap.poll()?;
    let view = bootstrap.view.clone();
    drop(bootstrap);
    if completed {
        let _ = state.bridge.lock().map_err(|_| "Settings are unavailable.")?.reload_settings();
        let _ = spawn_readiness_probe(app, None, UiVoskProbe::FullValidation);
    }
    Ok(view)
}

#[tauri::command(async)]
fn host_start_bootstrap(state: State<'_, HostState>) -> Result<BootstrapView, String> {
    let readiness = state.readiness.lock().map_err(|_| "Readiness is unavailable.")?.clone();
    let busy = state.setup.lock().map_err(|_| "Setup is unavailable.")?.as_ref()
        .is_some_and(|center| center.snapshot(&readiness).actions.iter().any(|action| action.running));
    if busy { return Err("Wait for the current repair step to finish.".into()); }
    let mut bootstrap = state.bootstrap.lock().map_err(|_| "Starter setup is unavailable.")?;
    bootstrap.start()?;
    Ok(bootstrap.view.clone())
}

/// The repair checklist: what each workflow needs and whether it is there.
#[tauri::command]
async fn host_repair_status(state: State<'_, HostState>) -> Result<Vec<crate::repair::RepairItem>, String> {
    let store = state.store.clone();
    tauri::async_runtime::spawn_blocking(move || crate::repair::check(&store))
        .await
        .map_err(|_| "The repair check could not run.".to_owned())
}

/// Every model Phorminx can use, with its kinds and the features using it.
#[tauri::command]
async fn models_registry(state: State<'_, HostState>) -> Result<Vec<crate::model_registry::RegistryEntry>, String> {
    let store = state.store.clone();
    tauri::async_runtime::spawn_blocking(move || crate::model_registry::list(&store))
        .await
        .map_err(|_| "The model list could not be read.".to_owned())
}

/// Removes a model no feature uses (the Models page's Remove).
#[tauri::command]
async fn models_remove(family: String, name: String, state: State<'_, HostState>) -> Result<String, String> {
    let store = state.store.clone();
    tauri::async_runtime::spawn_blocking(move || crate::model_registry::remove(&store, &family, &name))
        .await
        .map_err(|_| "The model could not be removed.".to_owned())?
}

/// Installs an Ollama model by exact name; `expected` is the kind needed.
#[tauri::command]
fn models_pull(name: String, expected: Option<String>) -> Result<crate::model_registry::PullView, String> {
    crate::model_registry::start_pull(&name, expected.as_deref())
}

#[tauri::command]
fn models_pull_status() -> crate::model_registry::PullView {
    crate::model_registry::pull_status()
}

/// Stops using a model for one feature; the feature falls back to its
/// default, and the returned note says what that is.
#[tauri::command(async)]
fn models_unassign(slot: String, app: tauri::AppHandle, state: State<'_, HostState>) -> Result<String, String> {
    match slot.as_str() {
        "formatting" | "search" => {
            let mut candidate = state
                .bridge
                .lock()
                .map_err(|_| "Settings are unavailable.")?
                .settings()
                .clone();
            let note = if slot == "formatting" {
                candidate.formatting.ollama_model = None;
                candidate.formatting.ollama_model_identity = None;
                // Only Light formatting works without a local model.
                if !matches!(candidate.formatting.strength, FormattingStrength::Raw | FormattingStrength::Light) {
                    candidate.formatting.strength = FormattingStrength::Light;
                }
                "Formatting no longer uses a local model; dictation gets Light formatting."
            } else {
                candidate.search.embedding_model = None;
                "Search no longer uses a model; it finds exact words only."
            };
            state.execute(UiCommand::SaveSettings(candidate))?;
            Ok(note.into())
        }
        "meetings" | "fallback" | "translation" => {
            app.state::<MeetingTauriState>().unassign_model(&slot)?;
            Ok(match slot.as_str() {
                "meetings" => "The meeting and investigation assistant has no model until you choose one.",
                "fallback" => "The meeting assistant has no fallback model.",
                _ => "Live translation is off until you choose a model.",
            }
            .into())
        }
        _ => Err("That feature has no model to remove.".into()),
    }
}

/// "Use for…": points one feature at an installed model of the right kind,
/// through the same settings and meeting paths as the Settings pages.
#[tauri::command(async)]
fn models_assign(
    slot: String,
    name: String,
    app: tauri::AppHandle,
    state: State<'_, HostState>,
) -> Result<String, String> {
    let entries = crate::model_registry::list(&state.store);
    let entry = crate::model_registry::check_assignable(&entries, &slot, &name)?;
    let feature = match slot.as_str() {
        "formatting" | "search" => {
            let mut candidate = state
                .bridge
                .lock()
                .map_err(|_| "Settings are unavailable.")?
                .settings()
                .clone();
            if slot == "formatting" {
                candidate.formatting.ollama_model_identity = Some(
                    OllamaModelIdentity::new(
                        entry.digest.as_deref().ok_or("The model has no verified digest.")?,
                        entry.size_bytes.ok_or("The model has no verified size.")?,
                    )
                    .map_err(|error| error.to_string())?,
                );
                candidate.formatting.ollama_model = Some(entry.name.clone());
            } else {
                candidate.search.embedding_model = Some(entry.name.clone());
            }
            state.execute(UiCommand::SaveSettings(candidate))?;
            if slot == "formatting" { "Formatting" } else { "Search" }
        }
        other => {
            app.state::<MeetingTauriState>().assign_model(other, &entry.name)?;
            match other {
                "meetings" => "The meeting and investigation assistant",
                "fallback" => "The meeting fallback",
                _ => "Live translation",
            }
        }
    };
    Ok(format!("{feature} now uses {}.", entry.name))
}

#[tauri::command(async)]
fn host_cancel_bootstrap(state: State<'_, HostState>) -> Result<BootstrapView, String> {
    let mut bootstrap = state.bootstrap.lock().map_err(|_| "Starter setup is unavailable.")?;
    bootstrap.cancel_after_step()?;
    Ok(bootstrap.view.clone())
}

#[tauri::command(async)]
fn host_cancel_setup_action(id: String, state: State<'_, HostState>) -> Result<(), String> {
    state
        .setup
        .lock()
        .map_err(|_| "Setup is unavailable.")?
        .as_mut()
        .ok_or("Setup is unavailable in this session.")?
        .cancel(&id)
        .map_err(str::to_owned)
}

/// Why "Reinstall Phorminx" must wait, if something is recording or setting up.
pub(crate) fn reinstall_blocker(app: &tauri::AppHandle) -> Option<String> {
    let host = app.try_state::<HostState>()?;
    if host.bootstrap.lock().is_ok_and(|bootstrap| bootstrap.child.is_some()) {
        return Some("Setup is running. Wait for it to finish, then reinstall.".into());
    }
    // A scheduled update starts its own installer when Phorminx exits.
    if host.updates.lock().is_ok_and(|updates| updates.snapshot().scheduled) {
        return Some("An update is waiting to install. Restart Phorminx to finish it, then reinstall if something is still wrong.".into());
    }
    if host.status.lock().is_ok_and(|status| matches!(
        *status,
        UiRuntimeStatus::Listening | UiRuntimeStatus::Transcribing | UiRuntimeStatus::Refining
    )) {
        return Some("A dictation is in progress. Finish it first, then reinstall.".into());
    }
    let meeting = app.state::<MeetingTauriState>().snapshot(u64::MAX).ok().flatten();
    if meeting.is_some_and(|meeting| meeting.capture != "idle") {
        return Some("A meeting is being recorded. Stop the recording first, then reinstall.".into());
    }
    None
}

/// Ask the runtime to exit, as "Restart to update" does.
pub(crate) fn request_quit(app: &tauri::AppHandle) -> bool {
    app.try_state::<HostState>()
        .is_some_and(|host| host.events.send(ProductShellEvent::QuitRequested).is_ok())
}

/// The sidebar's Stop button: quits Phorminx the same way the tray's Quit does.
/// The page asks "Are you sure?" first and warns when a meeting is recording.
#[tauri::command]
fn host_quit(app: tauri::AppHandle) -> Result<(), String> {
    if request_quit(&app) {
        Ok(())
    } else {
        Err("Phorminx could not stop. Quit it from its tray icon instead.".into())
    }
}

/// Restart Phorminx the way saving settings does.
pub(crate) fn request_settings_restart(app: &tauri::AppHandle) {
    if let Some(host) = app.try_state::<HostState>() {
        let _ = host.events.send(ProductShellEvent::RuntimeReloadRequested(
            crate::ui_bridge::UiMutation::SettingsSaved,
        ));
    }
}

pub(crate) fn settings_store(app: &tauri::AppHandle) -> Option<SettingsStore> {
    app.try_state::<HostState>().map(|host| host.store.clone())
}

/// The bundled pages and configuration, embedded once for both windows.
pub(crate) fn app_context() -> tauri::Context<tauri::Wry> {
    tauri::generate_context!()
}

fn update_idle(app: &tauri::AppHandle) -> bool {
    let host = app.state::<HostState>();
    // Let onboarding present its opt-out before background delivery begins.
    if host.bootstrap_allowed { return false; }
    let runtime_idle = host.status.lock().is_ok_and(|status| !matches!(
        *status,
        UiRuntimeStatus::Starting | UiRuntimeStatus::Listening
            | UiRuntimeStatus::Transcribing | UiRuntimeStatus::Refining
    ));
    let meeting_idle = app.state::<MeetingTauriState>()
        .snapshot(u64::MAX)
        .ok()
        .flatten()
        .is_some_and(|meeting| meeting.capture == "idle");
    runtime_idle && meeting_idle
}

#[tauri::command(async)]
fn host_update_snapshot(app: tauri::AppHandle, state: State<'_, HostState>) -> Result<UpdateView, String> {
    let idle = update_idle(&app);
    let mut updates = state.updates.lock().map_err(|_| "Updates are unavailable.")?;
    updates.poll(idle);
    Ok(updates.snapshot())
}

#[tauri::command(async)]
fn host_update_action(kind: String, enabled: Option<bool>, app: tauri::AppHandle, state: State<'_, HostState>) -> Result<UpdateView, String> {
    let idle = update_idle(&app);
    let mut updates = state.updates.lock().map_err(|_| "Updates are unavailable.")?;
    updates.poll(idle);
    match kind.as_str() {
        "check" => updates.check_now(),
        "download" => updates.download_now(),
        "install-on-exit" => updates.install_on_exit(idle)?,
        "restart-now" => {
            updates.restart_to_update(idle, false)?;
            state.events.send(ProductShellEvent::QuitRequested)
                .map_err(|_| "Phorminx could not restart. Close it from the tray to finish updating.")?;
        }
        "daily-checks" => updates.set_daily_checks(enabled.ok_or("Choose on or off.")?)?,
        "automatic-install" => updates.set_automatic_install(enabled.ok_or("Choose on or off.")?)?,
        "release-notes" => crate::update_center::open_release_notes()?,
        _ => return Err("Unknown update action.".into()),
    }
    Ok(updates.snapshot())
}

#[tauri::command(async)]
fn host_snapshot(state: State<'_, HostState>) -> Result<HostView, String> {
    Ok(HostView {
        route: format!(
            "{:?}",
            *state.route.lock().map_err(|_| "Route is unavailable.")?
        )
        .to_lowercase(),
        runtime_status: format!(
            "{:?}",
            *state
                .status
                .lock()
                .map_err(|_| "Runtime state is unavailable.")?
        )
        .to_lowercase(),
        notice: state
            .notice
            .lock()
            .map_err(|_| "Status is unavailable.")?
            .clone(),
    })
}

#[tauri::command(async)]
fn host_action(kind: String, state: State<'_, HostState>) -> Result<(), String> {
    let event = match kind.as_str() {
        "test-dictation" => ProductShellEvent::TestDictation,
        "begin-shortcut-capture" => ProductShellEvent::ShortcutCapture(true),
        "end-shortcut-capture" => ProductShellEvent::ShortcutCapture(false),
        "start-after-setup" => {
            if !state.bootstrap_allowed { return Err("Phorminx is already running.".into()) }
            if state.bootstrap.lock().map_err(|_| "Setup is unavailable.")?.child.is_some() {
                return Err("Wait for starter setup to finish.".into());
            }
            let readiness = state.readiness.lock().map_err(|_| "Readiness is unavailable.")?;
            if readiness.microphone.state != UiReadinessState::Ready
                || (readiness.whisper.state != UiReadinessState::Ready
                    && readiness.vosk.state != UiReadinessState::Ready)
            {
                return Err("Finish installing a speech engine and check microphone access first.".into());
            }
            ProductShellEvent::RuntimeReloadRequested(crate::ui_bridge::UiMutation::SettingsSaved)
        }
        _ => return Err("Unknown host action.".into()),
    };
    state
        .events
        .send(event)
        .map_err(|_| "The dictation host is unavailable.".into())
}

#[tauri::command(async)]
fn host_select_whisper_model(
    manifest_id: String,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let variant = AccurateModelVariant::from_manifest_id(&manifest_id)
        .ok_or("Choose a supported Whisper model.")?;
    if let Ok(mut pending) = state.install_only.lock() {
        *pending = None;
    }
    state
        .events
        .send(ProductShellEvent::ChangeWhisperModel(variant))
        .map_err(|_| "The model manager is unavailable.".into())
}

/// Settings › Models chooses Instant (select) or the Models page only
/// installs it (no select).
#[tauri::command(async)]
fn host_install_vosk(select: Option<bool>, state: State<'_, HostState>) -> Result<(), String> {
    state
        .events
        .send(if select.unwrap_or(true) {
            ProductShellEvent::InstallVerifiedVoskAssets
        } else {
            ProductShellEvent::InstallVoskOnly
        })
        .map_err(|_| "The model manager is unavailable.".into())
}

/// The Models page: download and verify a Whisper model without changing
/// what dictation uses.
#[tauri::command(async)]
fn host_install_whisper_model(
    manifest_id: String,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let variant = AccurateModelVariant::from_manifest_id(&manifest_id)
        .ok_or("Choose a supported Whisper model.")?;
    *state
        .install_only
        .lock()
        .map_err(|_| "The model manager is unavailable.")? = Some(variant);
    state
        .events
        .send(ProductShellEvent::ChangeWhisperModel(variant))
        .map_err(|_| "The model manager is unavailable.".into())
}

#[tauri::command(async)]
fn feedback_snapshot(state: State<'_, HostState>) -> Result<FeedbackView, String> {
    let mut feedback = state
        .feedback
        .lock()
        .map_err(|_| "Feedback is unavailable.")?;
    feedback.poll();
    Ok(feedback.snapshot())
}

#[tauri::command(async)]
fn feedback_update(
    text: String,
    diagnostics: bool,
    comment: Option<bool>,
    consent: Option<bool>,
    display_name: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let mut feedback = state
        .feedback
        .lock()
        .map_err(|_| "Feedback is unavailable.")?;
    feedback.update_draft(text, diagnostics)?;
    feedback.set_comment(
        comment.unwrap_or(false),
        consent.unwrap_or(false),
        display_name.unwrap_or_default(),
    )
}

/// The review window's controls in the feedback window: tidy the draft with
/// the local formatting model before sending it.
#[tauri::command(async)]
fn feedback_reformat(
    strength: String,
    instruction: Option<String>,
    state: State<'_, HostState>,
) -> Result<(), String> {
    let strength = match strength.as_str() {
        "light" => FormattingStrength::Light,
        "balanced" => FormattingStrength::Balanced,
        "strong" => FormattingStrength::Strong,
        "structured" => FormattingStrength::Structured,
        "custom" => FormattingStrength::Custom,
        _ => return Err("Choose a supported formatting.".into()),
    };
    let settings = state.store.load().map_err(|error| error.to_string())?;
    let instruction = match instruction.filter(|text| !text.trim().is_empty()) {
        Some(instruction) => Some(
            state
                .bridge
                .lock()
                .map_err(|_| "Prompts are unavailable.")?
                .resolve_instructions(&instruction)
                .text,
        ),
        None => None,
    };
    state
        .feedback
        .lock()
        .map_err(|_| "Feedback is unavailable.")?
        .start_reformat(strength, instruction.as_deref(), &settings)
}

fn feedback_database(state: &HostState) -> Result<PathBuf, String> {
    state
        .store
        .path()
        .parent()
        .map(|directory| directory.join("phorminx.db"))
        .ok_or_else(|| "Your feedback history is unavailable.".to_owned())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FeedbackHistoryItem {
    id: String,
    kind: String,
    sent_at_ms: i64,
    text: String,
    status: String,
    resolution_note: Option<String>,
    resolved_at_ms: Option<i64>,
    checked_at_ms: Option<i64>,
}

/// Reports and comments sent from this computer, newest first.
#[tauri::command]
async fn feedback_history(state: State<'_, HostState>) -> Result<Vec<FeedbackHistoryItem>, String> {
    let database = feedback_database(&state)?;
    tauri::async_runtime::spawn_blocking(move || crate::feedback_status::history(&database))
        .await
        .map_err(|_| "Your feedback history could not be read.".to_owned())?
        .map(|records| {
            records
                .into_iter()
                .map(|record| FeedbackHistoryItem {
                    id: record.id,
                    kind: record.kind,
                    sent_at_ms: record.sent_at_ms,
                    text: record.text,
                    status: record.status,
                    resolution_note: record.resolution_note,
                    resolved_at_ms: record.resolved_at_ms,
                    checked_at_ms: record.checked_at_ms,
                })
                .collect()
        })
}

/// Asks phorminx.net about every open report now; returns how many were solved.
#[tauri::command]
async fn feedback_check_now(app: tauri::AppHandle, state: State<'_, HostState>) -> Result<usize, String> {
    let database = feedback_database(&state)?;
    let resolved = tauri::async_runtime::spawn_blocking({
        let database = database.clone();
        move || crate::feedback_status::check(&database, true)
    })
    .await
    .map_err(|_| "The status check could not run.".to_owned())??;
    announce_resolved(&app, &database, &resolved);
    Ok(resolved.len())
}

#[tauri::command]
async fn feedback_forget(id: String, state: State<'_, HostState>) -> Result<(), String> {
    let database = feedback_database(&state)?;
    tauri::async_runtime::spawn_blocking(move || crate::feedback_status::forget(&database, &id))
        .await
        .map_err(|_| "That item could not be removed.".to_owned())?
}

#[tauri::command]
async fn feedback_remove_comment(id: String, state: State<'_, HostState>) -> Result<(), String> {
    let database = feedback_database(&state)?;
    tauri::async_runtime::spawn_blocking(move || crate::feedback_status::remove_comment(&database, &id))
        .await
        .map_err(|_| "The comment could not be removed.".to_owned())?
}

/// Tells the user, once per report, that the team solved it.
fn announce_resolved(app: &tauri::AppHandle, database: &std::path::Path, resolved: &[crate::feedback_status::Resolved]) {
    for item in resolved {
        let detail = match &item.note {
            Some(note) => format!("\"{}\" · {note}", item.preview),
            None => format!("\"{}\"", item.preview),
        };
        show_notice_toast(app, "Your report was resolved", &detail);
        crate::feedback_status::mark_notified(database, &item.id);
    }
}

/// A small, unfocused corner notice that closes itself.
fn show_notice_toast(app: &tauri::AppHandle, title: &str, detail: &str) {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
    let label = format!("notice-toast-{sequence}");
    let payload = serde_json::json!({ "title": title, "detail": detail, "error": false });
    let (width, height) = (380.0, 92.0);
    let mut builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("tauri-preview/toast.html".into()))
        .title("Phorminx")
        .inner_size(width, height)
        .resizable(false)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .initialization_script(format!("window.__PHORMINX_TOAST__ = {payload};"));
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor();
        let area = monitor.work_area();
        let x = area.position.x as f64 / scale + area.size.width as f64 / scale - width - 18.0;
        let y = area.position.y as f64 / scale + area.size.height as f64 / scale - height - 18.0;
        builder = builder.position(x, y);
    }
    if builder.build().is_ok() {
        let handle = app.clone();
        let _ = thread::Builder::new()
            .name("phorminx-notice-toast".into())
            .spawn(move || {
                thread::sleep(Duration::from_secs(8));
                if let Some(window) = handle.get_webview_window(&label) {
                    let _ = window.destroy();
                }
            });
    }
}

#[tauri::command(async)]
fn feedback_action(kind: String, state: State<'_, HostState>) -> Result<(), String> {
    let mut feedback = state
        .feedback
        .lock()
        .map_err(|_| "Feedback is unavailable.")?;
    match kind.as_str() {
        "record" => {
            let settings = state.store.load().map_err(|error| error.to_string())?;
            feedback.start_recording(&settings, &state.store);
            Ok(())
        }
        "stop" => {
            feedback.stop_recording();
            Ok(())
        }
        "send" => {
            let settings = state.store.load().map_err(|error| error.to_string())?;
            feedback.send_report(&settings)
        }
        "close" => {
            feedback.close_window();
            Ok(())
        }
        _ => Err("Unknown feedback action.".into()),
    }
}

#[tauri::command]
async fn host_open_feedback(app: tauri::AppHandle, state: State<'_, HostState>) -> Result<(), String> {
    present_feedback(&app, &state, false)
}

/// Published benchmark results: the bundled copy, or a read-only refresh
/// from the repository when `online` is set.
#[tauri::command]
async fn benchmarks_load(online: bool) -> Result<crate::benchmarks::BenchmarkCollection, String> {
    if !online {
        return Ok(crate::benchmarks::bundled());
    }
    tauri::async_runtime::spawn_blocking(crate::benchmarks::refreshed)
        .await
        .map_err(|_| "Benchmarks are unavailable.".to_owned())
}

/// One archived benchmark report for the report picker.
#[tauri::command]
async fn benchmarks_report(
    id: String,
    online: bool,
) -> Result<phorminx_core::benchmark_report::BenchmarkFile, String> {
    tauri::async_runtime::spawn_blocking(move || crate::benchmarks::report(&id, online))
        .await
        .map_err(|_| "Benchmarks are unavailable.".to_owned())?
}

pub struct TauriShell {
    controls: Sender<ProductShellControl>,
    events: Receiver<ProductShellEvent>,
    thread: Option<JoinHandle<()>>,
}

impl TauriShell {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        store: SettingsStore,
        database_path: PathBuf,
        initial_route: UiRoute,
        initial_status: UiRuntimeStatus,
        initial_vosk_probe: UiVoskProbe,
        initially_visible: bool,
        loaded_whisper: Option<WhisperReadiness>,
    ) -> Result<Self, String> {
        let (control_tx, control_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("phorminx-tauri-shell".into())
            .spawn(move || {
                let result = run_shell(
                    store,
                    database_path,
                    initial_route,
                    initial_status,
                    initial_vosk_probe,
                    loaded_whisper,
                    initially_visible,
                    control_rx,
                    event_tx.clone(),
                    ready_tx.clone(),
                );
                if let Err(message) = result {
                    let _ = ready_tx.send(Err(message.clone()));
                    let _ = event_tx.send(ProductShellEvent::Failed(message));
                }
            })
            .map_err(|error| error.to_string())?;
        ready_rx
            .recv()
            .map_err(|_| "The Tauri shell exited during startup.")??;
        Ok(Self {
            controls: control_tx,
            events: event_rx,
            thread: Some(thread),
        })
    }

    pub fn send(&self, control: ProductShellControl) -> Result<(), String> {
        self.controls
            .send(control)
            .map_err(|_| "The Tauri shell is unavailable.".into())
    }

    pub fn focus(&self, route: UiRoute) -> Result<(), String> {
        self.send(ProductShellControl::Focus(route))
    }

    pub fn events(&self) -> &Receiver<ProductShellEvent> {
        &self.events
    }

    pub fn shutdown(mut self) -> Result<(), String> {
        self.stop()
    }

    fn stop(&mut self) -> Result<(), String> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let _ = self.controls.send(ProductShellControl::Quit);
        thread
            .join()
            .map_err(|_| "The Tauri shell panicked.".into())
    }
}

impl Drop for TauriShell {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn run_shell(
    store: SettingsStore,
    database_path: PathBuf,
    initial_route: UiRoute,
    initial_status: UiRuntimeStatus,
    initial_vosk_probe: UiVoskProbe,
    loaded_whisper: Option<WhisperReadiness>,
    initially_visible: bool,
    controls: Receiver<ProductShellControl>,
    events: Sender<ProductShellEvent>,
    ready: SyncSender<Result<(), String>>,
) -> Result<(), String> {
    // Built-in prompts join the library, and prompt fields that still hold
    // free text point at prompts, before anything reads them.
    if let Some(directory) = store.path().parent()
        && let Ok(persistence) = phorminx_persistence::Persistence::open(&database_path)
        && let Err(error) = crate::builtin_prompts::prepare(
            &store,
            &persistence,
            &phorminx_assistant::ConfigStore::new(directory.join("assistant.json")),
            now_ms(),
        )
    {
        eprintln!("event=prompt_prepare_failed error={error}");
    }
    let bridge =
        UiBridge::open(store.clone(), &database_path).map_err(|error| error.to_string())?;
    // Starts the engine only; Tor stays off until the user enables messaging.
    let messaging = MessagingHost::start(&store, &database_path);
    let library = LibrarySearchWorker::spawn(database_path).ok();
    let initial_readiness = UiReadinessSnapshot::checking(bridge.settings(), &store);
    let setup = SetupCenter::open(store.clone(), Arc::new(BenchmarkUnavailable)).ok();
    let updates = UpdateCenter::new(store.resolve_asset_path(std::path::Path::new("updates")));
    let bootstrap_allowed = initial_route == UiRoute::Setup && initial_status == UiRuntimeStatus::NeedsAttention;
    let bootstrap = BootstrapCenter::new(
        store.resolve_asset_path(std::path::Path::new("setup-status.json")), bootstrap_allowed);
    let meeting = MeetingTauriState::start(store.clone())?;
    let investigations = InvestigationTauriState::start(store.clone());
    let reinstall = crate::tauri_reinstall::ReinstallState::new(
        store.path().parent().map(std::path::Path::to_path_buf).unwrap_or_default(),
        false,
    );
    let host = HostState {
        bridge: Mutex::new(bridge),
        store,
        readiness: Mutex::new(initial_readiness),
        setup: Mutex::new(setup),
        updates: Mutex::new(updates),
        bootstrap: Mutex::new(bootstrap),
        bootstrap_allowed,
        feedback: Mutex::new(FeedbackPanel::default()),
        library: Mutex::new(library),
        library_generation: AtomicU64::new(0),
        route: Mutex::new(initial_route),
        install_only: Mutex::new(None),
        status: Mutex::new(initial_status),
        notice: Mutex::new(String::new()),
        review: Mutex::new(ReviewPanel::default()),
        prompt_focus: Mutex::new(None),
        events: events.clone(),
    };
    let stopping = Arc::new(AtomicBool::new(false));
    let pump = Arc::new(Mutex::new(None::<JoinHandle<()>>));
    let pump_for_setup = pump.clone();
    let stopping_for_setup = stopping.clone();
    let events_for_close = events.clone();
    let result = tauri::Builder::default()
        .any_thread()
        .manage(meeting)
        .manage(investigations)
        .manage(host)
        .manage(messaging)
        .manage(reinstall)
        .manage(crate::tauri_keep_awake::KeepAwakeState::default())
        .invoke_handler(tauri::generate_handler![
            crate::tauri_keep_awake::keep_awake_snapshot,
            crate::tauri_keep_awake::keep_awake_set,
            crate::tauri_integrations::integrations_list,
            crate::tauri_integrations::integrations_pair,
            crate::tauri_integrations::integrations_cancel_pair,
            crate::tauri_integrations::integrations_approve,
            crate::tauri_integrations::integrations_set_enabled,
            crate::tauri_integrations::integrations_remove,
            crate::tauri_launcher::launcher_tree_get,
            crate::tauri_launcher::launcher_tree_edit,
            crate::tauri_meetings::meeting_snapshot,
            crate::tauri_meetings::meeting_actions,
            crate::tauri_meetings::meeting_save_action,
            crate::tauri_meetings::meeting_delete_action,
            crate::tauri_meetings::meeting_provider,
            crate::tauri_meetings::meeting_save_provider,
            crate::tauri_meetings::meeting_action,
            crate::tauri_meetings::meeting_layout,
            crate::tauri_meetings::meeting_save_translation,
            crate::tauri_meetings::meeting_save_devices,
            crate::tauri_meetings::meeting_theme,
            crate::tauri_meetings::ai_link_setup,
            crate::tauri_meeting_plans::meeting_plans,
            crate::tauri_home::host_home_snapshot,
            crate::tauri_meeting_plans::meeting_plan,
            crate::tauri_meeting_plans::meeting_plan_save,
            crate::tauri_meeting_plans::meeting_plan_delete,
            crate::tauri_meeting_plans::meeting_plan_materials,
            crate::tauri_meeting_plans::meeting_plan_add_document,
            crate::tauri_meeting_plans::meeting_plan_briefing,
            crate::tauri_meeting_plans::meeting_plan_suggest_items,
            crate::tauri_meeting_plans::meeting_plan_start,
            crate::tauri_investigations::investigation_overview,
            crate::tauri_investigations::investigation_create,
            crate::tauri_investigations::investigation_rename,
            crate::tauri_investigations::investigation_delete,
            crate::tauri_investigations::investigation_set_active,
            crate::tauri_investigations::investigation_detail,
            crate::tauri_investigations::investigation_search,
            crate::tauri_investigations::investigation_add_text,
            crate::tauri_investigations::investigation_add_link,
            crate::tauri_investigations::investigation_add_image,
            crate::tauri_investigations::investigation_update_item,
            crate::tauri_investigations::investigation_delete_item,
            crate::tauri_investigations::investigation_retry,
            crate::tauri_investigations::investigation_image,
            crate::tauri_investigations::investigation_ocr_lines,
            crate::tauri_investigations::investigation_diagram,
            crate::tauri_investigations::investigation_save_layout,
            crate::tauri_investigations::investigation_export,
            crate::tauri_investigations::investigation_models,
            crate::tauri_investigations::investigation_capture_shortcut,
            crate::tauri_investigations::investigation_capture_clipboard,
            crate::tauri_investigations::investigation_voice,
            crate::tauri_investigations::investigation_assistant,
            crate::tauri_investigations::investigation_ai_link,
            crate::tauri_investigations::investigation_capture_window,
            crate::tauri_investigations::investigation_capture_submit,
            crate::tauri_investigations::investigation_snip,
            crate::tauri_investigations::investigation_capture_close,
            crate::tauri_investigations::investigation_open_request,
            host_snapshot,
            host_app_snapshot,
            host_input_devices,
            host_history_text,
            host_library_search,
            host_library_update,
            host_select_route,
            host_quit,
            host_save_preferences,
            host_custom_instructions,
            host_save_dictation_settings,
            host_save_privacy_settings,
            host_save_meeting_settings,
            host_save_lexicon,
            host_delete_lexicon,
            host_profile_detail,
            host_save_profile,
            host_delete_profile,
            host_setup_snapshot,
            host_start_setup_action,
            host_cancel_setup_action,
            host_bootstrap_snapshot,
            host_start_bootstrap,
            host_cancel_bootstrap,
            host_repair_status,
            models_registry,
            models_pull,
            models_pull_status,
            models_assign,
            models_unassign,
            host_update_snapshot,
            host_update_action,
            crate::tauri_reinstall::reinstall_snapshot,
            crate::tauri_reinstall::reinstall_start,
            crate::tauri_reinstall::reinstall_finish,
            crate::tauri_reinstall::reinstall_take_auto_setup,
            crate::tauri_reinstall::reinstall_dismiss,
            crate::tauri_reinstall::reinstall_restore,
            crate::tauri_reinstall::reinstall_restore_status,
            host_action,
            host_select_whisper_model,
            host_install_vosk,
            host_install_whisper_model,
            models_remove,
            feedback_snapshot,
            feedback_update,
            feedback_action,
            feedback_reformat,
            feedback_history,
            feedback_check_now,
            feedback_forget,
            feedback_remove_comment,
            host_open_feedback,
            review_snapshot,
            review_reformat,
            review_copy,
            review_replace,
            review_close,
            prompts_list,
            prompt_versions,
            prompt_save,
            prompt_restore,
            prompt_usages,
            prompt_reset,
            prompt_delete,
            prompt_open,
            prompt_take_focus,
            crate::tauri_messaging::host_messaging_snapshot,
            crate::tauri_messaging::host_messaging_enable,
            crate::tauri_messaging::host_messaging_disable,
            crate::tauri_messaging::host_messaging_set_name,
            crate::tauri_messaging::host_messaging_invite,
            crate::tauri_messaging::host_messaging_redeem,
            crate::tauri_messaging::host_messaging_conversation,
            crate::tauri_messaging::host_messaging_send,
            crate::tauri_messaging::host_messaging_focus,
            crate::tauri_messaging::host_messaging_contact,
            crate::tauri_messaging::host_messaging_launcher_key,
            crate::tauri_messaging::host_messaging_dictate,
            crate::tauri_messaging::host_messaging_draft,
            crate::tauri_messaging::host_messaging_draft_action,
            crate::tauri_messaging::host_messaging_arrival,
            crate::tauri_messaging::host_messaging_arrival_open,
            crate::tauri_messaging::host_messaging_arrival_notice,
            benchmarks_load,
            benchmarks_report,
        ])
        .setup(move |app| {
            // Once an hour, ask about open reports not checked for a day.
            if let Some(database) = app.state::<HostState>().store.path().parent().map(|directory| directory.join("phorminx.db")) {
                let handle = app.handle().clone();
                let _ = thread::Builder::new()
                    .name("phorminx-feedback-status".into())
                    .spawn(move || loop {
                        thread::sleep(Duration::from_secs(60));
                        if let Ok(resolved) = crate::feedback_status::check(&database, false) {
                            announce_resolved(&handle, &database, &resolved);
                        }
                        thread::sleep(Duration::from_secs(59 * 60));
                    });
            }
            if !initially_visible {
                if let Some(window) = app.get_webview_window("main") {
                    window.hide()?;
                }
            }
            let handle = app.handle().clone();
            if let Some(profile) = app.state::<HostState>().store.path().parent() {
                // Shared with the launcher, which may have created it first.
                crate::integrations::Service::global(profile).start_background_refresh();
                crate::tauri_integrations::spawn_arrival_notices(handle.clone());
            }
            crate::tauri_investigations::install_quick_capture(&handle);
            crate::tauri_meeting_plans::spawn_reminders(handle.clone());
            app.state::<MessagingHost>()
                .spawn_draft_listener(handle.clone());
            spawn_readiness_probe(handle.clone(), loaded_whisper, initial_vosk_probe)
                .map_err(|error| tauri::Error::Anyhow(anyhow::anyhow!(error)))?;
            let stopping = stopping_for_setup.clone();
            let pump_thread = thread::Builder::new()
                .name("phorminx-tauri-controls".into())
                .spawn(move || control_loop(handle, controls, stopping))
                .map_err(|error| tauri::Error::Anyhow(error.into()))?;
            *pump_for_setup
                .lock()
                .map_err(|_| tauri::Error::Anyhow(anyhow::anyhow!("control slot unavailable")))? =
                Some(pump_thread);
            let _ = ready.send(Ok(()));
            Ok(())
        })
        .on_window_event(move |window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == "feedback" {
                    // The feedback X is an actual window close. Keeping a
                    // hidden WebView here can leave a failed/blank renderer
                    // around forever and make the next open reuse it.
                    if let Ok(mut feedback) =
                        window.app_handle().state::<HostState>().feedback.lock()
                    {
                        feedback.close_window();
                    }
                } else if window.label() == REVIEW_WINDOW {
                    if let Ok(mut review) = window.app_handle().state::<HostState>().review.lock() {
                        review.close();
                    }
                } else {
                    api.prevent_close();
                    let _ = window.hide();
                    if window.label() == "main" {
                        let _ = events_for_close.send(ProductShellEvent::Hidden);
                    }
                }
            }
        })
        .build(app_context())
        // `Builder::run` ends in tao's `EventLoop::run`, which calls
        // `process::exit` when the loop stops. That killed the whole process
        // on Quit, before the runtime could clean up or relaunch after a
        // settings save. `run_return` hands control back to the caller.
        .map(|app| {
            app.run_return(|_, _| {});
        });
    stopping.store(true, Ordering::Release);
    if let Some(pump) = pump.lock().map_err(|_| "Control slot unavailable.")?.take() {
        let _ = pump.join();
    }
    result.map_err(|error| error.to_string())
}

fn spawn_readiness_probe(
    app: tauri::AppHandle,
    loaded_whisper: Option<WhisperReadiness>,
    vosk_probe: UiVoskProbe,
) -> Result<(), String> {
    thread::Builder::new()
        .name("phorminx-tauri-readiness".into())
        .spawn(move || {
            let host = app.state::<HostState>();
            let settings = match host.store.load() {
                Ok(settings) => settings,
                Err(_) => return,
            };
            let Ok(ollama) = OllamaClient::new(
                OllamaEndpoint::default(),
                ClientTimeouts {
                    connect: Duration::from_millis(500),
                    response_headers: Duration::from_secs(2),
                    response_body: Duration::from_secs(2),
                    overall: Duration::from_secs(3),
                },
            ) else {
                return;
            };
            let snapshot = UiReadinessSnapshot::probe(
                &settings,
                &host.store,
                &ollama,
                loaded_whisper.as_ref(),
                vosk_probe,
            );
            if let Ok(mut readiness) = host.readiness.lock() {
                *readiness = snapshot.clone();
            }
            if let Ok(mut setup) = host.setup.lock()
                && let Some(center) = setup.as_mut()
            {
                let _ = center.replan(&settings, &snapshot);
            }
            host.configure_library();
        })
        .map(|_| ())
        .map_err(|error| error.to_string())
}

fn control_loop(
    app: tauri::AppHandle,
    controls: Receiver<ProductShellControl>,
    stopping: Arc<AtomicBool>,
) {
    let mut next_update_tick = std::time::Instant::now() + Duration::from_secs(10);
    while !stopping.load(Ordering::Acquire) {
        if std::time::Instant::now() >= next_update_tick {
            let host = app.state::<HostState>();
            let idle = update_idle(&app);
            if let Ok(mut updates) = host.updates.lock() {
                updates.poll(idle);
                let window_visible = app.webview_windows().values().any(|window| window.is_visible().unwrap_or(false));
                if idle
                    && !window_visible
                    && phorminx_windows::user_idle_duration().is_some_and(|away| updates.idle_restart_due(away))
                    && updates.restart_to_update(idle, true).is_ok()
                {
                    let _ = host.events.send(ProductShellEvent::QuitRequested);
                }
            }
            next_update_tick = std::time::Instant::now() + Duration::from_secs(5);
        }
        let control = match controls.recv_timeout(Duration::from_millis(200)) {
            Ok(control) => control,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        };
        let host = app.state::<HostState>();
        match control {
            ProductShellControl::Feedback => {
                if let Err(error) = present_feedback(&app, &host, true) {
                    host.notice(&error);
                }
            }
            ProductShellControl::FocusActions => focus_route(&app, &host, UiRoute::Actions),
            ProductShellControl::StartMeeting => {
                let meeting = app.state::<MeetingTauriState>();
                match meeting.send(WorkspaceEvent::StartMeeting) {
                    Ok(()) => {
                        if let Err(error) = open_companion(&app) {
                            host.notice(&error);
                        }
                    }
                    Err(_) => host.notice("Meeting could not start."),
                }
            }
            ProductShellControl::TriggerAction(action) => {
                let meeting = app.state::<MeetingTauriState>();
                if meeting
                    .send(WorkspaceEvent::TriggerAction(action.id))
                    .is_err()
                {
                    host.notice("Action could not start.");
                }
            }
            ProductShellControl::Focus(route) => focus_route(&app, &host, route),
            ProductShellControl::SetRuntimeStatus(status) => {
                if let Ok(mut current) = host.status.lock() {
                    *current = status;
                }
                crate::tauri_investigations::set_runtime_busy(
                    &app,
                    matches!(
                        status,
                        UiRuntimeStatus::Listening
                            | UiRuntimeStatus::Transcribing
                            | UiRuntimeStatus::Refining
                    ),
                );
                if let Ok(library) = host.library.lock()
                    && let Some(worker) = library.as_ref()
                {
                    worker.handle().set_paused(matches!(
                        status,
                        UiRuntimeStatus::Listening
                            | UiRuntimeStatus::Transcribing
                            | UiRuntimeStatus::Refining
                    ));
                }
            }
            ProductShellControl::Refresh => {
                let _ = app
                    .state::<MeetingTauriState>()
                    .send(WorkspaceEvent::Refresh);
            }
            ProductShellControl::ModelDownloadProgress(percent) => {
                host.notice(&format!("Model download: {percent}%"))
            }
            ProductShellControl::ModelDownloaded { variant, .. }
                if host
                    .install_only
                    .lock()
                    .map(|mut pending| pending.take() == Some(variant))
                    .unwrap_or(false) =>
            {
                host.notice("Model downloaded and verified.");
            }
            ProductShellControl::ModelDownloaded { path, variant } => {
                let candidate = host.bridge.lock().ok().map(|bridge| {
                    let mut candidate = bridge.settings().clone();
                    candidate.recognition.model_path = path;
                    candidate.recognition.accurate_model = variant;
                    candidate.startup.onboarding_complete = true;
                    candidate
                });
                if let Some(candidate) = candidate {
                    match host.execute(UiCommand::SaveSettings(candidate)) {
                        Ok(()) => host.notice("Model downloaded, verified and selected."),
                        Err(error) => host.notice(&error),
                    }
                } else {
                    host.notice("Model downloaded, but settings are unavailable.");
                }
            }
            ProductShellControl::ModelDownloadFailed => host.notice("Model download failed."),
            ProductShellControl::VoskInstallFailed(_) => host.notice("Vosk installation failed."),
            ProductShellControl::VoskInstalled => host.notice("Vosk is installed and verified."),
            ProductShellControl::ActivationBlocked(_) => {
                host.notice("That action is unavailable right now.")
            }
            ProductShellControl::OpenReview(seed) => {
                if let Ok(mut review) = host.review.lock() {
                    review.open(*seed);
                }
                if open_review(&app).is_err() {
                    host.notice("The review panel could not be opened.");
                }
            }
            ProductShellControl::ReviewResult {
                notice,
                replaced_text,
            } => {
                if let Ok(mut review) = host.review.lock() {
                    if let Some(text) = replaced_text.as_deref() {
                        review.replaced(text);
                    }
                    review.set_notice(notice);
                }
            }
            ProductShellControl::OpenMessages => {
                app.state::<MessagingHost>().request_page();
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.show();
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            ProductShellControl::MessageContact { contact_id } => {
                if let Err(error) = app.state::<MessagingHost>().dictate(&app, contact_id) {
                    host.notice(&error);
                }
            }
            ProductShellControl::Investigation(request) => {
                crate::tauri_investigations::launcher_request(&app, request);
            }
            ProductShellControl::IntegrationTrigger {
                app_id,
                app_name,
                action_id,
            } => {
                crate::tauri_integrations::launcher_trigger(&app, app_id, app_name, action_id);
            }
            ProductShellControl::Quit => {
                app.exit(0);
                break;
            }
        }
    }
}

/// Shows the main window on Meetings (the companion's "Open in Phorminx").
pub(crate) fn focus_meetings(app: &tauri::AppHandle) {
    if let Some(host) = app.try_state::<HostState>() {
        focus_route(app, &host, UiRoute::Meetings);
    }
}

fn focus_route(app: &tauri::AppHandle, host: &HostState, route: UiRoute) {
    if let Ok(mut current) = host.route.lock() {
        *current = route;
    }
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PromptView {
    id: i64,
    name: String,
    tags: Vec<String>,
    body: String,
    version: i64,
    updated_at_ms: i64,
    /// Set for a prompt Phorminx ships with.
    builtin_key: Option<String>,
    /// A built-in whose text differs from the shipped one.
    builtin_edited: bool,
    /// Every place the prompt is used.
    used_by: Vec<String>,
}

/// The meeting and Action configuration, for "Used by".
fn assistant_config(state: &HostState) -> Option<phorminx_assistant::AssistantConfig> {
    let directory = state.store.path().parent()?;
    phorminx_assistant::ConfigStore::new(directory.join("assistant.json"))
        .load()
        .ok()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PromptVersionView {
    version: i64,
    name: String,
    body: String,
    created_at_ms: i64,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[tauri::command(async)]
fn prompts_list(state: State<'_, HostState>) -> Result<Vec<PromptView>, String> {
    let assistant = assistant_config(&state);
    let mut bridge = state.bridge.lock().map_err(|_| "Prompts are unavailable.")?;
    bridge.reload_settings().map_err(|error| error.to_string())?;
    let prompts = bridge.prompts().map_err(|error| error.to_string())?;
    let mut usages = bridge.prompt_usage_map(assistant.as_ref());
    Ok(prompts
        .into_iter()
        .map(|prompt| PromptView {
            builtin_edited: prompt.builtin_edited(),
            used_by: usages.remove(&prompt.id).unwrap_or_default(),
            id: prompt.id,
            name: prompt.name,
            tags: prompt.tags,
            body: prompt.body,
            version: prompt.version,
            updated_at_ms: prompt.updated_at_ms,
            builtin_key: prompt.builtin_key,
        })
        .collect())
}

#[tauri::command(async)]
fn prompt_versions(id: i64, state: State<'_, HostState>) -> Result<Vec<PromptVersionView>, String> {
    let versions = state
        .bridge
        .lock()
        .map_err(|_| "Prompts are unavailable.")?
        .prompt_versions(id)
        .map_err(|error| error.to_string())?;
    Ok(versions
        .into_iter()
        .map(|version| PromptVersionView {
            version: version.version,
            name: version.name,
            body: version.body,
            created_at_ms: version.created_at_ms,
        })
        .collect())
}

#[tauri::command(async)]
fn prompt_save(
    id: Option<i64>,
    name: String,
    tags: Vec<String>,
    body: String,
    state: State<'_, HostState>,
) -> Result<i64, String> {
    let bridge = state.bridge.lock().map_err(|_| "Prompts are unavailable.")?;
    let saved = bridge
        .save_prompt(
            id,
            &phorminx_persistence::PromptDraft { name, tags, body },
            now_ms(),
        )
        .map_err(|error| error.to_string())?;
    bridge.apply_prompt_changes();
    Ok(saved)
}

#[tauri::command(async)]
fn prompt_restore(id: i64, version: i64, state: State<'_, HostState>) -> Result<(), String> {
    state
        .bridge
        .lock()
        .map_err(|_| "Prompts are unavailable.")?
        .restore_prompt(id, version, now_ms())
        .map_err(|error| error.to_string())?;
    if let Ok(bridge) = state.bridge.lock() {
        bridge.apply_prompt_changes();
    }
    Ok(())
}

/// Every place that refers to the prompt, so deleting it can warn first.
#[tauri::command(async)]
fn prompt_usages(id: i64, state: State<'_, HostState>) -> Result<Vec<String>, String> {
    let assistant = assistant_config(&state);
    let mut bridge = state.bridge.lock().map_err(|_| "Prompts are unavailable.")?;
    bridge.reload_settings().map_err(|error| error.to_string())?;
    Ok(bridge
        .prompt_usage_map(assistant.as_ref())
        .remove(&id)
        .unwrap_or_default())
}

/// Saves a built-in prompt's shipped text as its newest version.
#[tauri::command(async)]
fn prompt_reset(id: i64, state: State<'_, HostState>) -> Result<(), String> {
    state
        .bridge
        .lock()
        .map_err(|_| "Prompts are unavailable.")?
        .reset_prompt(id, now_ms())
        .map_err(|error| error.to_string())
}

#[tauri::command(async)]
fn prompt_delete(id: i64, state: State<'_, HostState>) -> Result<(), String> {
    state
        .bridge
        .lock()
        .map_err(|_| "Prompts are unavailable.")?
        .delete_prompt(id)
        .map_err(|error| error.to_string())
}

/// Opens a prompt in the main window's Prompts page, from any window.
#[tauri::command(async)]
fn prompt_open(id: i64, app: tauri::AppHandle, state: State<'_, HostState>) -> Result<(), String> {
    *state.prompt_focus.lock().map_err(|_| "Prompts are unavailable.")? = Some(id);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
    Ok(())
}

#[tauri::command(async)]
fn prompt_take_focus(state: State<'_, HostState>) -> Result<Option<i64>, String> {
    Ok(state
        .prompt_focus
        .lock()
        .map_err(|_| "Prompts are unavailable.")?
        .take())
}

const REVIEW_WINDOW: &str = "review";

fn open_review(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(REVIEW_WINDOW) {
        window.show().map_err(|_| "Review could not be shown.")?;
        window
            .set_focus()
            .map_err(|_| "Review could not be focused.")?;
        return Ok(());
    }
    WebviewWindowBuilder::new(
        app,
        REVIEW_WINDOW,
        WebviewUrl::App("tauri-preview/review.html".into()),
    )
    .title("Phorminx · Review")
    .inner_size(560.0, 460.0)
    .min_inner_size(400.0, 340.0)
    .resizable(true)
    .always_on_top(true)
    .focused(true)
    .build()
    .map_err(|_| "Review could not be opened.")?;
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ReviewWindowView {
    revision: u64,
    text: String,
    strength: &'static str,
    can_replace: bool,
    busy: bool,
    formatting_note: Option<String>,
    notice: String,
}

fn strength_name(strength: FormattingStrength) -> &'static str {
    match strength {
        FormattingStrength::Raw => "raw",
        FormattingStrength::Light => "light",
        FormattingStrength::Balanced => "balanced",
        FormattingStrength::Strong => "strong",
        FormattingStrength::Structured => "structured",
        FormattingStrength::Custom => "custom",
    }
}

#[tauri::command(async)]
fn review_snapshot(state: State<'_, HostState>) -> Result<ReviewWindowView, String> {
    let view = state
        .review
        .lock()
        .map_err(|_| "Review is unavailable.")?
        .snapshot();
    Ok(ReviewWindowView {
        revision: view.revision,
        text: view.text,
        strength: strength_name(view.strength),
        can_replace: view.can_replace,
        busy: view.busy,
        formatting_note: view.formatting_note,
        notice: view.notice,
    })
}

#[tauri::command(async)]
fn review_reformat(
    text: String,
    strength: String,
    instruction: Option<String>,
    state: State<'_, HostState>,
) -> Result<Option<String>, String> {
    let strength = match strength.as_str() {
        "light" => FormattingStrength::Light,
        "balanced" => FormattingStrength::Balanced,
        "strong" => FormattingStrength::Strong,
        "structured" => FormattingStrength::Structured,
        "custom" => FormattingStrength::Custom,
        _ => return Err("Choose a supported formatting.".into()),
    };
    let settings = state.store.load().map_err(|error| error.to_string())?;
    let instruction = match instruction {
        Some(instruction) => Some(
            state
                .bridge
                .lock()
                .map_err(|_| "Prompts are unavailable.")?
                .resolve_instructions(&instruction)
                .text,
        ),
        None => None,
    };
    state
        .review
        .lock()
        .map_err(|_| "Review is unavailable.")?
        .start_reformat(
            &text,
            strength,
            instruction.as_deref(),
            move |profile, text| crate::review::reformat_with_local_model(&settings, profile, text),
        )?;
    Ok(None)
}

#[tauri::command(async)]
fn review_copy(text: String, state: State<'_, HostState>) -> Result<Option<String>, String> {
    if text.trim().is_empty() {
        return Err("There is no text to copy.".into());
    }
    phorminx_windows::copy_and_maybe_paste(None, &text)
        .map_err(|_| "The clipboard is unavailable. Try again.")?;
    let notice = "Copied. Paste it wherever you need it.".to_owned();
    if let Ok(mut review) = state.review.lock() {
        review.set_notice(notice.clone());
    }
    Ok(Some(notice))
}

#[tauri::command(async)]
fn review_replace(text: String, state: State<'_, HostState>) -> Result<Option<String>, String> {
    if text.trim().is_empty() {
        return Err("There is no text to insert.".into());
    }
    state
        .events
        .send(ProductShellEvent::ReviewReplace(text))
        .map_err(|_| "Phorminx could not reach the pasted text.")?;
    Ok(None)
}

#[tauri::command(async)]
fn review_close(app: tauri::AppHandle, state: State<'_, HostState>) -> Result<(), String> {
    if let Ok(mut review) = state.review.lock() {
        review.close();
    }
    if let Some(window) = app.get_webview_window(REVIEW_WINDOW) {
        let _ = window.destroy();
    }
    Ok(())
}

fn open_feedback(app: &tauri::AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window("feedback") {
        window.show().map_err(|_| "Feedback could not be shown.")?;
        window
            .set_focus()
            .map_err(|_| "Feedback could not be focused.")?;
    } else {
        let height = feedback_height(app);
        WebviewWindowBuilder::new(
            app,
            "feedback",
            WebviewUrl::App("tauri-preview/feedback.html".into()),
        )
        .title("Phorminx · Feedback")
        .inner_size(FEEDBACK_WIDTH, height)
        .min_inner_size(420.0, 400.0)
        .center()
        .resizable(true)
        .build()
        .map_err(|_| "Feedback could not be opened.")?;
    }
    Ok(())
}

const FEEDBACK_WIDTH: f64 = 600.0;
/// Tall enough for the whole form without scrolling; the website comment
/// option makes it about 820 px, which scrolls.
const FEEDBACK_HEIGHT: f64 = 780.0;
/// Room left for the title bar and a little space around the window.
const FEEDBACK_SCREEN_MARGIN: f64 = 60.0;

/// The feedback window's height in logical pixels, clamped to the work area
/// of the monitor the main window is on (else the primary monitor).
fn feedback_height(app: &tauri::AppHandle) -> f64 {
    let monitor = app
        .get_webview_window("main")
        .and_then(|window| window.current_monitor().ok().flatten())
        .or_else(|| app.primary_monitor().ok().flatten());
    let available = monitor.map(|monitor| {
        f64::from(monitor.work_area().size.height) / monitor.scale_factor().max(0.5)
    });
    clamped_feedback_height(available)
}

fn clamped_feedback_height(work_area_height: Option<f64>) -> f64 {
    match work_area_height {
        Some(available) if available.is_finite() && available > 0.0 => {
            FEEDBACK_HEIGHT.min(available - FEEDBACK_SCREEN_MARGIN).max(400.0)
        }
        _ => FEEDBACK_HEIGHT,
    }
}

fn present_feedback(
    app: &tauri::AppHandle,
    host: &HostState,
    auto_record: bool,
) -> Result<(), String> {
    let settings = host.store.load().map_err(|error| error.to_string())?;
    host.feedback
        .lock()
        .map_err(|_| "Feedback is unavailable.")?
        .open(&settings, &host.store, auto_record);
    open_feedback(app)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_bridge::UiMutation;

    #[test]
    fn feedback_window_fits_the_work_area() {
        assert_eq!(clamped_feedback_height(None), 780.0);
        assert_eq!(clamped_feedback_height(Some(1040.0)), 780.0);
        assert_eq!(clamped_feedback_height(Some(728.0)), 668.0);
        assert_eq!(clamped_feedback_height(Some(300.0)), 400.0);
    }

    #[test]
    fn startup_registration_is_dispatched_before_runtime_restart() {
        let (send, receive) = mpsc::channel();
        dispatch_settings_outcome(
            &send,
            UiCommandOutcome {
                mutation: UiMutation::SettingsSaved,
                effects: vec![UiEffect::ReloadRuntime, UiEffect::ApplyLaunchAtLogin(true)],
            },
        )
        .unwrap();
        assert_eq!(receive.try_recv().unwrap(), ProductShellEvent::ApplyLaunchAtLogin(true));
        assert_eq!(
            receive.try_recv().unwrap(),
            ProductShellEvent::RuntimeReloadRequested(UiMutation::SettingsSaved)
        );
    }
}
