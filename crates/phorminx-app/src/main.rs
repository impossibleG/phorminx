#![cfg_attr(all(windows, feature = "desktop"), windows_subsystem = "windows")]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow};
use clap::{Parser, ValueEnum};
use phorminx_app::incremental::{
    BoundaryKind, CHUNK_OVERLAP, IncrementalPlanner, MergeExpectation, SILENCE_PROBE_DURATION,
    merge_overlapping, strip_known_non_speech_annotations,
};
use phorminx_app::launcher_investigations::{
    InvestigationChoice, InvestigationPanel, InvestigationRequest, LauncherInvestigations,
};
use phorminx_app::launcher_messaging::LauncherMessaging;
use phorminx_app::launcher_tree::{Fire, LauncherView, TreeChoice};
use phorminx_app::lifecycle::{LifecycleLog, error_chain, profile_instance_scope};
use phorminx_app::model::{
    ModelDownload, ModelDownloadEvent, identify_pinned_model, model_for_variant,
};
use phorminx_app::performance_runtime::{
    RuntimeActivityKind, RuntimeActivityLease, WorkloadCoordinator, production_workload_coordinator,
};
#[cfg(not(feature = "tauri-shell"))]
use phorminx_app::product_shell::ProductShell;
use phorminx_app::product_shell::{ProductShellControl, ProductShellEvent};
use phorminx_app::review::{
    ReviewSeed, fallback_label, formatting_fallback_note, formatting_summary, passes_warning,
};
use phorminx_app::runtime::text_for_insertion;
use phorminx_app::runtime::{
    AppIo, AppRuntime, FinishedAudio, InsertDisposition, ReleaseTiming, RuntimeNotice, UiStatus,
};
use phorminx_app::settings::{
    AccurateBackendPreference, AccurateModelVariant, FormattingStrength, HistoryRetention,
    OllamaLifecycle, OllamaModelIdentity, RecognitionMode, RecordingMode, RuntimeFormatting,
    Settings, SettingsStore,
};
#[cfg(feature = "tauri-shell")]
use phorminx_app::tauri_shell::TauriShell as ProductShell;
use phorminx_app::ui_bridge::{UiMutation, UiRoute, UiRuntimeStatus, UiVoskProbe};
use phorminx_audio::{
    DeferredCapturedAudio, ExtendedCaptureConfig, ExtendedCaptureFactory, ExtendedCaptureFault,
    ExtendedCapturedAudio, ExtendedRecording, ExtendedStorageKind, OwnershipAcknowledger,
    WHISPER_SAMPLE_RATE, input_devices,
};
#[cfg(test)]
use phorminx_core::recommended_audio_context;
use phorminx_core::{
    AudioClip, DictationId, RuntimeState, SpeechRecognizer, Transcript, TranscriptionOptions,
    normalize_transcript,
};
use phorminx_ollama::{
    CancellationToken, ClientTimeouts, DocumentFormatDisposition, FormatProfile, KeepAlive,
    ModelName, OllamaClient, OllamaEndpoint, SelectionPolicy,
};
use phorminx_persistence::{
    AppProfile, CasePolicy, DictationDraft, ExecutableIdentity, FormattingStyle,
    InsertionPreference, LexiconEntry, NewLexiconEntry, Persistence, RetentionPolicy,
    TerminalMetadata, TimingMetadata,
};
use phorminx_session::SampleRange;
use phorminx_vosk::{
    AssetLayout as VoskAssetLayout, FinalizedSegment as VoskFinalizedSegment, VoskModel,
    VoskSession,
};
use phorminx_whisper::{
    WhisperBackendPreference, WhisperError, WhisperReadiness, WhisperRecognizer,
};
use phorminx_windows::{
    ClipboardOnlyReason, GlobalHoldHotkey, HistoryItem, HistoryWindow, HistoryWindowEvent,
    HoldEvent, InsertionOutcome, LexiconCasePolicy, LexiconDraft, LexiconItem, LexiconWindow,
    LexiconWindowEvent, OverlayEvent, OverlayStatus, ProfileFormatting, ProfileInsertion,
    ProfileItem, ProfileWindow, ProfileWindowEvent, ReplaceOutcome, SettingsAccurateBackend,
    SettingsAccurateModel, SettingsForm, SettingsFormatting, SettingsHistoryRetention,
    SettingsOllamaLifecycle, SettingsRecognitionMode, SettingsRecordingMode, SettingsWindow,
    SettingsWindowEvent, SingleInstance, SingleInstanceError, StatusOverlay, SystemTray,
    TargetSnapshot, TrayEvent, TrayStatus, activate_existing_window, choose_zip_archive,
    copy_and_maybe_paste, replace_inserted_text, set_launch_at_login,
};

#[cfg(feature = "desktop")]
use phorminx_windows::show_error_dialog;

#[derive(Debug, Parser)]
#[command(name = "phorminx")]
#[command(about = "Local-first Windows push-to-talk dictation")]
struct Cli {
    /// Override the settings file for this run (relative paths use the current directory).
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    model: Option<PathBuf>,
    #[arg(long)]
    language: Option<String>,
    /// Recordings quieter than this RMS value are treated as silence.
    #[arg(long)]
    minimum_rms: Option<f32>,
    /// Override transcript formatting for this run.
    #[arg(long, value_enum)]
    formatting: Option<FormattingCli>,
    /// Start every service and then exit cleanly without accepting dictation.
    #[arg(long, hide = true)]
    smoke_test: bool,
    /// Cycle through every fixed overlay state without loading speech recognition.
    #[arg(long, hide = true)]
    overlay_demo: bool,
    /// Start ready in the tray without showing the product shell.
    #[arg(long, hide = true)]
    background: bool,
    /// Open the branded setup experience without starting a recording engine.
    #[arg(long, conflicts_with = "smoke_test")]
    setup: bool,
    /// Set by a settings restart: wait for the previous process to release
    /// its instance slot instead of focusing it and exiting.
    #[arg(long, hide = true)]
    restarted: bool,
    /// Open only the "Reinstall Phorminx" flow (the Repair Phorminx shortcut).
    /// Settings and the database are not loaded, so this works when they are damaged.
    #[arg(long, conflicts_with_all = ["smoke_test", "setup", "after_reinstall"])]
    reinstall: bool,
    /// Set by the reinstall helper when it reopens Phorminx.
    #[arg(long, hide = true)]
    after_reinstall: bool,
}

/// How long a restarted process waits for its predecessor to finish cleanup.
const RESTART_SLOT_WAIT: Duration = Duration::from_secs(30);
/// Cleanup after the event loop must not strand a requested restart.
const SHUTDOWN_WATCHDOG: Duration = Duration::from_secs(12);
/// The review panel behind the pill's Expand button lives in the Tauri shell.
const REVIEW_PANEL_AVAILABLE: bool = cfg!(feature = "tauri-shell");

#[derive(Clone, Copy, Debug, ValueEnum)]
enum FormattingCli {
    Raw,
    Light,
    Balanced,
    Strong,
    Custom,
}

impl From<FormattingCli> for FormattingStrength {
    fn from(value: FormattingCli) -> Self {
        match value {
            FormattingCli::Raw => Self::Raw,
            FormattingCli::Light => Self::Light,
            FormattingCli::Balanced => Self::Balanced,
            FormattingCli::Strong => Self::Strong,
            FormattingCli::Custom => Self::Custom,
        }
    }
}

fn main() {
    if let Err(error) = run() {
        report_fatal_error(&error);
        std::process::exit(1);
    }
}

const FATAL_STARTUP_MESSAGE: &str = "Phorminx could not initialize its local services. Your settings and recordings were not changed. Restart Phorminx; if the problem continues, reinstall the current release.";

fn report_fatal_error(error: &anyhow::Error) {
    // Fatal startup surfaces are intentionally content-free. The underlying
    // error chain may contain a user name, model path, or settings path.
    let _ = error;
    #[cfg(feature = "desktop")]
    show_error_dialog("Phorminx could not start", FATAL_STARTUP_MESSAGE);

    #[cfg(not(feature = "desktop"))]
    eprintln!("{FATAL_STARTUP_MESSAGE}");
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    let default_settings_path = SettingsStore::default_for_current_user()
        .ok()
        .map(|store| store.path().to_path_buf());
    let requested_settings_path = match cli.config.as_ref() {
        Some(path) => SettingsStore::new(path.clone())
            .ok()
            .map(|store| store.path().to_path_buf()),
        None => default_settings_path.clone(),
    };
    let startup_clock = Instant::now();
    let lifecycle = requested_settings_path
        .as_deref()
        .and_then(LifecycleLog::for_settings);
    let instance_scope = match (&requested_settings_path, &default_settings_path) {
        (Some(requested), Some(default)) => profile_instance_scope(requested, default),
        (Some(requested), None) => profile_instance_scope(requested, Path::new("")),
        (None, _) => None,
    };
    record_lifecycle(
        lifecycle.as_ref(),
        &format!(
            "event=runtime_start version={} restarted={} isolated_profile={}",
            phorminx_app::updates::current_version(),
            cli.restarted,
            instance_scope.is_some()
        ),
    );
    let acquired = if cli.restarted {
        SingleInstance::acquire_waiting(instance_scope.as_deref(), RESTART_SLOT_WAIT)
    } else {
        SingleInstance::acquire_for_profile(instance_scope.as_deref())
    };
    let instance = match acquired {
        Ok(instance) => instance,
        Err(SingleInstanceError::AlreadyRunning) if cli.reinstall => {
            let _ = activate_existing_window();
            #[cfg(feature = "desktop")]
            show_error_dialog(
                "Phorminx is already open",
                "Use \"Reinstall Phorminx\" in Setup & repair in Phorminx, or quit Phorminx from its tray icon and open Repair Phorminx again.",
            );
            return Ok(());
        }
        Err(SingleInstanceError::AlreadyRunning) => {
            record_lifecycle(
                lifecycle.as_ref(),
                &format!(
                    "event=runtime_start_deferred reason=already_running restarted={}",
                    cli.restarted
                ),
            );
            for _ in 0..20 {
                if activate_existing_window() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(50));
            }
            return Ok(());
        }
        Err(error) => {
            return Err(error).context("failed to acquire the Phorminx process slot");
        }
    };
    if cli.reinstall {
        return run_reinstall_mode(requested_settings_path.as_deref(), instance);
    }
    // After a completed reinstall, open Setup & repair and run first-run setup.
    let reinstalled = cli.after_reinstall
        && requested_settings_path
            .as_deref()
            .and_then(Path::parent)
            .and_then(phorminx_app::reinstall::latest_status)
            .is_some_and(|status| status == "installed");
    if reinstalled {
        phorminx_app::reinstall::mark_after_reinstall();
        if let Ok(program_dir) = phorminx_app::reinstall::installed_program_dir() {
            phorminx_app::reinstall::remove_leftover_program_copies(&program_dir);
        }
    }
    if cli.after_reinstall {
        record_lifecycle(
            lifecycle.as_ref(),
            &format!("event=after_reinstall completed={reinstalled}"),
        );
    }
    let overlay = StatusOverlay::start().context("failed to start the status overlay")?;
    if cli.overlay_demo {
        for status in [
            OverlayStatus::Loading,
            OverlayStatus::Ready,
            OverlayStatus::Listening,
            OverlayStatus::Transcribing,
            OverlayStatus::Inserted,
            OverlayStatus::ClipboardReady,
            OverlayStatus::NoSpeech,
            OverlayStatus::Error,
        ] {
            show_status(&overlay, status);
            thread::sleep(Duration::from_millis(900));
        }
        overlay.shutdown()?;
        return Ok(());
    }

    let settings_store = match cli.config.clone() {
        Some(path) => SettingsStore::new(path),
        None => SettingsStore::default_for_current_user(),
    }
    .context("failed to resolve the settings file")?;
    let settings_file_exists = settings_store.path().is_file();
    let mut settings = settings_store.load().with_context(|| {
        format!(
            "failed to load settings from {}",
            settings_store.path().display()
        )
    })?;
    record_startup_phase(lifecycle.as_ref(), startup_clock, "settings");
    for note in settings.preserved.notes() {
        record_lifecycle(
            lifecycle.as_ref(),
            &format!("event=settings_compatibility note={note:?}"),
        );
    }
    if let Some(language) = cli.language {
        settings.recognition.language = language;
    }
    if let Some(minimum_rms) = cli.minimum_rms {
        settings.recognition.minimum_rms = minimum_rms;
    }
    if let Some(formatting) = cli.formatting {
        settings.formatting.strength = formatting.into();
    }
    prepare_effective_settings(&mut settings)?;
    let formatting = RuntimeFormatting::try_from(settings.formatting.strength)?;

    let model_override = cli.model.is_some();
    let model = match cli.model {
        Some(model) => model,
        None if settings_file_exists => {
            settings_store.resolve_model_path(&settings.recognition.model_path)
        }
        None => settings.recognition.model_path.clone(),
    };
    let model = if model.is_absolute() {
        model
    } else {
        std::env::current_dir()
            .context("failed to resolve the model path from the current directory")?
            .join(model)
    };
    let instant_model = settings_store.resolve_asset_path(&settings.recognition.instant_model_path);
    let instant_runtime =
        settings_store.resolve_asset_path(&settings.recognition.instant_runtime_path);

    let tray = SystemTray::start().context("failed to start the system tray")?;
    show_shell_status(&overlay, &tray, OverlayStatus::Loading, TrayStatus::Loading);
    let shutting_down = Arc::new(AtomicBool::new(false));
    #[cfg(not(feature = "desktop"))]
    {
        let shutdown_flag = Arc::clone(&shutting_down);
        ctrlc::set_handler(move || shutdown_flag.store(true, Ordering::Release))
            .context("failed to install the Ctrl+C handler")?;
    }

    let recognition_ready = match settings.recognition.mode {
        RecognitionMode::Accurate => model.is_file(),
        // This gate performs no native/model load. The worker below takes sole
        // ownership of the one full load and retains it for the process lifetime.
        RecognitionMode::Instant => matches!(
            phorminx_vosk::validate_asset_layout(
                &instant_runtime,
                &instant_model,
                &settings.recognition.language,
            ),
            VoskAssetLayout::Present { .. }
        ),
    };
    if !recognition_ready || cli.setup || reinstalled {
        if cli.smoke_test {
            return Err(anyhow!(
                "the selected local recognition engine is not ready"
            ));
        }
        return run_setup_mode(
            overlay,
            tray,
            settings_store,
            settings,
            model,
            shutting_down,
            instance,
            lifecycle,
        );
    }
    let verified_variant = if settings.recognition.mode == RecognitionMode::Accurate {
        let verified_variant =
            identify_pinned_model(&model).context("failed to verify Whisper model")?;
        if !model_override && settings.recognition.accurate_model != AccurateModelVariant::Custom {
            model_for_variant(settings.recognition.accurate_model)
                .context("the selected pinned Whisper model is unavailable")?;
            if verified_variant != Some(settings.recognition.accurate_model) {
                return Err(anyhow!(
                    "the selected pinned Whisper model does not match its verified manifest identity"
                ));
            }
        }
        if let Some(variant) = verified_variant
            && !variant.supports_language(&settings.recognition.language)
        {
            return Err(anyhow!(
                "the verified English-only Whisper model cannot transcribe language {}",
                settings.recognition.language
            ));
        }
        verified_variant
    } else {
        None
    };

    record_startup_phase(lifecycle.as_ref(), startup_clock, "model_verified");
    let mut effective_microphone = resolve_effective_microphone(&settings);

    let database_path = settings_store
        .path()
        .parent()
        .context("settings path has no parent directory")?
        .join("phorminx.db");
    let persistence = Persistence::open(&database_path).context("failed to open local history")?;
    persistence
        .history()
        .set_retention(
            retention_policy(settings.privacy.history_retention),
            now_ms(),
        )
        .context("failed to apply history retention")?;
    let aliases = persistence
        .lexicon()
        .list()
        .context("failed to load the personal lexicon")?;
    record_startup_phase(lifecycle.as_ref(), startup_clock, "database");
    let worker_formatting = WorkerFormatting::from_settings(&settings)?;
    let mut dictation_context = DictationContext::global(&settings, verified_variant)?;

    println!("Phorminx is loading its local recognition engine...");
    let recognizer = match settings.recognition.mode {
        RecognitionMode::Accurate => RecognizerConfig::Accurate {
            model: model.clone(),
            backend: whisper_backend_preference(settings.recognition.accurate_backend),
        },
        RecognitionMode::Instant => RecognizerConfig::Instant {
            runtime_bundle: instant_runtime,
            model: instant_model,
            language: settings.recognition.language.clone(),
            minimum_rms: settings.recognition.minimum_rms,
        },
    };
    let worker = match TranscriptionWorker::start(
        recognizer,
        worker_formatting,
        aliases,
        database_path.clone(),
    ) {
        Ok(worker) => worker,
        Err(error) if settings.recognition.mode == RecognitionMode::Instant => {
            eprintln!(
                "dictation_id=0 state=Starting event=instant_startup_probe_failed recovery=setup"
            );
            drop(persistence);
            return run_setup_mode(
                overlay,
                tray,
                settings_store,
                settings,
                model,
                shutting_down,
                instance,
                lifecycle,
            )
            .with_context(|| format!("Instant recovery setup failed after: {error}"));
        }
        Err(error) => return Err(error),
    };

    record_startup_phase(lifecycle.as_ref(), startup_clock, "recognizer");
    let mut applied_interaction = settings.interaction.clone();
    let hotkey = GlobalHoldHotkey::start_with_bindings(phorminx_windows::ShortcutBindings::parse(
        &applied_interaction.launcher_shortcut,
        applied_interaction.direct_dictation_shortcut.as_deref(),
    )?)
    .context("failed to install the global hotkey")?;
    let mut launcher_open = false;
    let mut launcher_action_configs: Vec<phorminx_assistant::ActionConfig> = Vec::new();
    let mut launcher_messaging = LauncherMessaging::load(&persistence);
    let mut launcher_layout = launcher_messaging.layout(&[]);
    hotkey.set_messaging_slot(launcher_layout.panel_key());
    let mut launcher_investigations = LauncherInvestigations::load(&persistence);
    let mut investigation_panel = launcher_investigations.first_panel();
    let mut investigations_key =
        LauncherInvestigations::launcher_key(&launcher_taken_keys(&[], &launcher_layout));
    hotkey.set_investigations_slot(investigations_key);
    publish_investigation_keys(&hotkey, &launcher_investigations, investigation_panel);
    // Integrations: apps that registered for a launcher panel. The service
    // checks them in the background; the launcher only reads its last result.
    let integrations = phorminx_app::integrations::Service::global(
        settings_store
            .path()
            .parent()
            .context("settings path has no parent directory")?,
    );
    integrations.start_background_refresh();
    // The user's launcher tree: groups and actions on the free main keys.
    let launcher_tree_store = phorminx_app::launcher_tree::Store::new(
        settings_store
            .path()
            .parent()
            .context("settings path has no parent directory")?,
    );
    let mut launcher_view = LauncherView::default();
    // Keys pressed from the main panel to the group panel showing now.
    let mut tree_path: Vec<u8> = Vec::new();
    hotkey.set_tree_slots(&[], &[]);
    // A launcher voice note waiting for its dictation to start.
    let mut routed_voice: Option<i64> = None;
    let mut launcher_recording = false;
    let capture = ExtendedCaptureFactory::new(ExtendedCaptureConfig::new(
        settings_store
            .path()
            .parent()
            .context("settings path has no parent directory")?
            .join("temp")
            .join("audio-spool"),
    ))
    .context("failed to prepare extended audio capture")?;
    let mut runtime = AppRuntime::<TargetSnapshot, ExtendedRecording>::new_with_formatting(
        settings.recognition.minimum_rms,
        settings.recognition.language.clone(),
        formatting,
    )?;
    let mut incremental = IncrementalPlanner::default();
    let mut instant_pump = InstantPump::default();

    println!(
        "Ready. Press {} then 1 to dictate; press the shortcut again to stop.",
        settings.interaction.launcher_shortcut
    );
    log_state(None, runtime.state(), "ready");
    {
        let mut io = ProductionIo {
            overlay: &overlay,
            tray: &tray,
            worker: &worker,
            microphone: effective_microphone.as_deref(),
            context: &dictation_context,
            capture: &capture,
            released_at: None,
        };
        report_notices(runtime.announce_ready(&mut io));
    }
    if cli.smoke_test {
        shutting_down.store(true, Ordering::Release);
    }

    let mut product_shell = if cli.smoke_test {
        None
    } else {
        let route = if settings.startup.onboarding_complete {
            UiRoute::Home
        } else {
            UiRoute::Settings
        };
        Some(
            ProductShell::start(
                settings_store.clone(),
                database_path.clone(),
                route,
                UiRuntimeStatus::Ready,
                active_shell_vosk_probe(settings.recognition.mode),
                !cli.background,
                worker.readiness().cloned(),
            )
            .map_err(|error| anyhow!(error))
            .context("failed to start the product shell")?,
        )
    };
    record_startup_phase(lifecycle.as_ref(), startup_clock, "window");
    let mut settings_window = None;
    let mut history_window = None;
    let mut lexicon_window = None;
    let mut profile_window = None;
    let mut model_download = None;
    let mut restart_requested = false;
    let mut last_dictation: Option<LastDictation> = None;
    let mut last_shell_status = UiRuntimeStatus::Ready;
    let workloads = production_workload_coordinator();
    let mut active_dictation_activity: Option<RuntimeActivityLease> = None;

    let run_result: Result<()> = 'event_loop: loop {
        if shutting_down.load(Ordering::Acquire) {
            break Ok(());
        }
        match poll_shell_events(
            &tray,
            &overlay,
            ShellPoll {
                product_shell: product_shell.as_ref(),
                settings_window: &mut settings_window,
                history_window: &mut history_window,
                lexicon_window: &mut lexicon_window,
                profile_window: &mut profile_window,
                model_download: &mut model_download,
                settings_store: &settings_store,
                settings: &mut settings,
                effective_model: &model,
                loaded_whisper: worker.readiness(),
                persistence: Some(&persistence),
            },
        ) {
            Ok(ShellAction::Quit) => break Ok(()),
            Ok(ShellAction::Restart) => {
                restart_requested = true;
                break Ok(());
            }
            Ok(ShellAction::Resume) => {
                if let Err(error) = recover_runtime_after_resume(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    &mut incremental,
                    effective_microphone.as_deref(),
                    &dictation_context,
                    &capture,
                ) {
                    break Err(error);
                }
                if runtime.is_clean_idle() {
                    active_dictation_activity.take();
                }
                hotkey.set_dictation_busy(runtime.state() != RuntimeState::Idle);
                continue 'event_loop;
            }
            Ok(ShellAction::TestDictation) => {
                handle_test_dictation(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    effective_microphone.as_deref(),
                    &mut dictation_context,
                    &settings,
                    &persistence,
                    &capture,
                    &workloads,
                    &mut active_dictation_activity,
                )?;
            }
            Ok(ShellAction::ReloadAliases) => {
                worker.reload_aliases(
                    persistence
                        .lexicon()
                        .list()
                        .context("failed to reload the personal lexicon")?,
                )?;
            }
            Ok(ShellAction::ReviewReplace(text)) => {
                handle_review_replace(last_dictation.as_mut(), &text, product_shell.as_ref());
            }
            Ok(ShellAction::LiveSettings { formatting }) => {
                effective_microphone = resolve_effective_microphone(&settings);
                if formatting
                    && let Err(error) = apply_live_formatting(
                        &settings,
                        &worker,
                        &runtime,
                        &mut dictation_context,
                        verified_variant,
                    )
                {
                    record_lifecycle(
                        lifecycle.as_ref(),
                        &format!(
                            "event=live_formatting_failed recovery=restart error=\"{}\"",
                            error_chain(&error)
                        ),
                    );
                    restart_requested = true;
                    break Ok(());
                }
            }
            Ok(ShellAction::Continue) => {}
            Err(error) => break Err(error),
        }

        if applied_interaction != settings.interaction {
            hotkey.set_bindings(phorminx_windows::ShortcutBindings::parse(
                &settings.interaction.launcher_shortcut,
                settings.interaction.direct_dictation_shortcut.as_deref(),
            )?)?;
            applied_interaction = settings.interaction.clone();
            if launcher_open {
                overlay.set(OverlayStatus::Hidden)?;
                launcher_open = false;
            }
        }
        let hotkey_event = hotkey.events().recv_timeout(Duration::from_millis(25));

        // Tray Quit has priority over an activation or completed transcription that
        // arrived during the wait, preventing any new work or insertion after Quit.
        match poll_shell_events(
            &tray,
            &overlay,
            ShellPoll {
                product_shell: product_shell.as_ref(),
                settings_window: &mut settings_window,
                history_window: &mut history_window,
                lexicon_window: &mut lexicon_window,
                profile_window: &mut profile_window,
                model_download: &mut model_download,
                settings_store: &settings_store,
                settings: &mut settings,
                effective_model: &model,
                loaded_whisper: worker.readiness(),
                persistence: Some(&persistence),
            },
        ) {
            Ok(ShellAction::Quit) => break Ok(()),
            Ok(ShellAction::Restart) => {
                restart_requested = true;
                break Ok(());
            }
            Ok(ShellAction::Resume) => {
                if let Err(error) = recover_runtime_after_resume(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    &mut incremental,
                    effective_microphone.as_deref(),
                    &dictation_context,
                    &capture,
                ) {
                    break Err(error);
                }
                if runtime.is_clean_idle() {
                    active_dictation_activity.take();
                }
                hotkey.set_dictation_busy(runtime.state() != RuntimeState::Idle);
                continue 'event_loop;
            }
            Ok(ShellAction::TestDictation) => {
                handle_test_dictation(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    effective_microphone.as_deref(),
                    &mut dictation_context,
                    &settings,
                    &persistence,
                    &capture,
                    &workloads,
                    &mut active_dictation_activity,
                )?;
            }
            Ok(ShellAction::ReloadAliases) => {
                worker.reload_aliases(
                    persistence
                        .lexicon()
                        .list()
                        .context("failed to reload the personal lexicon")?,
                )?;
            }
            Ok(ShellAction::ReviewReplace(text)) => {
                handle_review_replace(last_dictation.as_mut(), &text, product_shell.as_ref());
            }
            Ok(ShellAction::LiveSettings { formatting }) => {
                effective_microphone = resolve_effective_microphone(&settings);
                if formatting
                    && let Err(error) = apply_live_formatting(
                        &settings,
                        &worker,
                        &runtime,
                        &mut dictation_context,
                        verified_variant,
                    )
                {
                    record_lifecycle(
                        lifecycle.as_ref(),
                        &format!(
                            "event=live_formatting_failed recovery=restart error=\"{}\"",
                            error_chain(&error)
                        ),
                    );
                    restart_requested = true;
                    break Ok(());
                }
            }
            Ok(ShellAction::Continue) => {}
            Err(error) => break Err(error),
        }

        // Normalize launcher actions into the existing, tested dictation path.
        // The launcher never activates a window, and its captured destination is
        // carried forward rather than recaptured after selecting an action.
        let hotkey_event = match hotkey_event {
            Ok(HoldEvent::LauncherRequested { target }) => {
                if runtime.state() == RuntimeState::Listening {
                    hotkey.set_launcher_open(false)?;
                    launcher_open = false;
                    launcher_recording = true;
                    Ok(HoldEvent::Started { target })
                } else if runtime.state() == RuntimeState::Idle {
                    launcher_open = true;
                    launcher_action_configs = settings_store
                        .path()
                        .parent()
                        .and_then(|dir| {
                            phorminx_assistant::ConfigStore::new(dir.join("assistant.json"))
                                .load()
                                .ok()
                        })
                        .map(|config| config.actions)
                        .unwrap_or_default();
                    let action_keys: Vec<u8> = launcher_action_configs
                        .iter()
                        .filter_map(|a| a.launcher_slot)
                        .collect();
                    launcher_messaging = LauncherMessaging::load(&persistence);
                    launcher_layout = launcher_messaging.layout(&action_keys);
                    hotkey.set_messaging_slot(launcher_layout.panel_key());
                    launcher_investigations = LauncherInvestigations::load(&persistence);
                    investigation_panel = launcher_investigations.first_panel();
                    investigations_key = LauncherInvestigations::launcher_key(
                        &launcher_taken_keys(&action_keys, &launcher_layout),
                    );
                    hotkey.set_investigations_slot(investigations_key);
                    publish_investigation_keys(
                        &hotkey,
                        &launcher_investigations,
                        investigation_panel,
                    );
                    // Keys saved actions, Messages and Investigations show; the
                    // launcher tree uses the rest.
                    let fixed_rows = phorminx_app::launcher_tree::fixed_rows(
                        &launcher_action_configs,
                        &launcher_layout,
                        investigations_key,
                    );
                    launcher_view = phorminx_app::launcher_tree::load_view(
                        &launcher_tree_store,
                        &integrations,
                        &launcher_action_configs,
                        &fixed_rows,
                    );
                    tree_path.clear();
                    hotkey.set_tree_slots(&launcher_view.hook_slots(), &launcher_view.dead_slots());
                    // Fresh results for the next opening; never waited on here.
                    integrations.refresh_async();
                    overlay.set_launcher_contacts(None)?;
                    overlay.set_launcher_dimmed(launcher_view.dead_slots());
                    overlay.set_launcher_actions(
                        fixed_rows
                            .into_iter()
                            .chain(launcher_view.main_rows())
                            .collect(),
                    )?;
                    // The hook already armed selection atomically. Reopening it
                    // here would race with a fast selection already in the queue.
                    overlay.set(launcher_overlay_status(&settings))?;
                    Err(RecvTimeoutError::Timeout)
                } else {
                    hotkey.set_launcher_open(false)?;
                    Err(RecvTimeoutError::Timeout)
                }
            }
            Ok(HoldEvent::LauncherDictate { target }) => {
                hotkey.set_launcher_open(false)?;
                launcher_open = false;
                overlay.set(OverlayStatus::Hidden)?;
                if runtime.state() == RuntimeState::Idle {
                    launcher_recording = true;
                    Ok(HoldEvent::Started { target })
                } else {
                    Err(RecvTimeoutError::Timeout)
                }
            }
            Ok(HoldEvent::LauncherDismissed) => {
                launcher_open = false;
                overlay.set(OverlayStatus::Hidden)?;
                overlay.set_launcher_contacts(None)?;
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherContacts) => {
                // The hook keeps the launcher open as the messaging contacts panel.
                overlay.set_launcher_contacts(Some(launcher_messaging.panel_rows()))?;
                overlay.set(launcher_overlay_status(&settings))?;
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherContact(key)) => {
                hotkey.set_launcher_open(false)?;
                launcher_open = false;
                overlay.set(OverlayStatus::Hidden)?;
                overlay.set_launcher_contacts(None)?;
                if let (Some(shell), Some(contact_id)) = (
                    product_shell.as_ref(),
                    launcher_messaging.contact_for_key(key),
                ) {
                    shell
                        .send(ProductShellControl::MessageContact { contact_id })
                        .map_err(anyhow::Error::msg)?;
                }
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherInvestigations) => {
                // The hook keeps the launcher open as the investigations panel.
                investigation_panel = launcher_investigations.first_panel();
                show_investigation_panel(
                    &hotkey,
                    &overlay,
                    &launcher_investigations,
                    investigation_panel,
                )?;
                overlay.set(launcher_overlay_status(&settings))?;
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherInvestigation { key, panel_open }) => {
                let choice = launcher_investigations.choice(investigation_panel, key);
                let active = launcher_investigations.active.clone();
                let next_panel = match choice {
                    Some(InvestigationChoice::Pick(id)) => launcher_investigations
                        .set_active(&persistence, Some(id))
                        .ok()
                        .map(|()| InvestigationPanel::Capture),
                    Some(InvestigationChoice::Switch) => Some(InvestigationPanel::Pick),
                    _ => None,
                };
                match next_panel {
                    Some(panel) if panel_open => {
                        investigation_panel = panel;
                        show_investigation_panel(
                            &hotkey,
                            &overlay,
                            &launcher_investigations,
                            panel,
                        )?;
                    }
                    _ => {
                        hotkey.set_launcher_open(false)?;
                        launcher_open = false;
                        overlay.set(OverlayStatus::Hidden)?;
                        overlay.set_launcher_panel(None)?;
                    }
                }
                let request = match choice {
                    Some(InvestigationChoice::Clipboard) => {
                        Some(InvestigationRequest::QuickCapture)
                    }
                    Some(InvestigationChoice::Image) => {
                        Some(InvestigationRequest::CaptureWindow("image"))
                    }
                    Some(InvestigationChoice::Link) => {
                        Some(InvestigationRequest::CaptureWindow("link"))
                    }
                    Some(InvestigationChoice::Note) => {
                        Some(InvestigationRequest::CaptureWindow("note"))
                    }
                    Some(InvestigationChoice::New) => {
                        Some(InvestigationRequest::CaptureWindow("new"))
                    }
                    Some(InvestigationChoice::Open) => active
                        .as_ref()
                        .map(|(id, _)| InvestigationRequest::Open(*id)),
                    Some(InvestigationChoice::Stop) => {
                        let _ = launcher_investigations.set_active(&persistence, None);
                        active
                            .as_ref()
                            .map(|(_, title)| InvestigationRequest::Stopped(title.clone()))
                    }
                    _ => None,
                };
                if let (Some(shell), Some(request)) = (product_shell.as_ref(), request) {
                    shell
                        .send(ProductShellControl::Investigation(request))
                        .map_err(anyhow::Error::msg)?;
                }
                match (choice, active) {
                    (Some(InvestigationChoice::Voice), Some((id, _)))
                        if runtime.state() == RuntimeState::Idle =>
                    {
                        // The normal launcher dictation, filed instead of pasted.
                        routed_voice = Some(id);
                        launcher_recording = true;
                        Ok(HoldEvent::Started { target: None })
                    }
                    _ => Err(RecvTimeoutError::Timeout),
                }
            }
            Ok(HoldEvent::LauncherTreePanel(slot)) => {
                // The hook keeps the launcher open as this group's panel.
                tree_path = vec![slot];
                if show_tree_panel(&hotkey, &overlay, &launcher_view, &tree_path)? {
                    overlay.set(launcher_overlay_status(&settings))?;
                } else {
                    tree_path.clear();
                    hotkey.set_launcher_open(false)?;
                    launcher_open = false;
                    overlay.set(OverlayStatus::Hidden)?;
                    overlay.set_launcher_panel(None)?;
                }
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherTreeBack) => {
                // Up one level; from a group on the main panel, the main panel.
                tree_path.pop();
                if tree_path.is_empty() {
                    overlay.set_launcher_panel(None)?;
                } else if !show_tree_panel(&hotkey, &overlay, &launcher_view, &tree_path)? {
                    tree_path.clear();
                    hotkey.set_launcher_open(false)?;
                    launcher_open = false;
                    overlay.set(OverlayStatus::Hidden)?;
                    overlay.set_launcher_panel(None)?;
                }
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::LauncherTreeKey { key, panel_open }) => {
                let choice = launcher_view.choice(&tree_path, key);
                let mut opened = false;
                if choice == TreeChoice::OpenGroup && panel_open {
                    tree_path.push(key);
                    opened = show_tree_panel(&hotkey, &overlay, &launcher_view, &tree_path)?;
                }
                if !opened {
                    tree_path.clear();
                    hotkey.set_launcher_open(false)?;
                    launcher_open = false;
                    overlay.set(OverlayStatus::Hidden)?;
                    overlay.set_launcher_panel(None)?;
                    if let TreeChoice::Fire(fire) = choice
                        && let Some(control) = tree_control(fire, &launcher_action_configs)
                    {
                        send_tree_control(product_shell.as_ref(), control)?;
                    }
                }
                Err(RecvTimeoutError::Timeout)
            }
            Ok(action @ (HoldEvent::LauncherMeetings | HoldEvent::LauncherAction(_))) => {
                hotkey.set_launcher_open(false)?;
                launcher_open = false;
                overlay.set(OverlayStatus::Hidden)?;
                // A tree action on the main panel: integration actions run even
                // without a main window.
                let tree_fire = match action {
                    HoldEvent::LauncherAction(slot)
                        if slot != 0
                            && !launcher_action_configs
                                .iter()
                                .any(|a| a.launcher_slot == Some(slot)) =>
                    {
                        match launcher_view.root_choice(slot) {
                            Some(TreeChoice::Fire(fire)) => {
                                tree_control(fire, &launcher_action_configs)
                            }
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(control) = tree_fire {
                    send_tree_control(product_shell.as_ref(), control)?;
                } else if let Some(shell) = product_shell.as_ref() {
                    let control = match action {
                        HoldEvent::LauncherAction(0) => Some(ProductShellControl::Feedback),
                        HoldEvent::LauncherAction(slot) => launcher_action_configs
                            .iter()
                            .find(|a| a.launcher_slot == Some(slot))
                            .cloned()
                            .map(ProductShellControl::TriggerAction)
                            .or_else(|| {
                                (launcher_layout.page_key() == Some(slot))
                                    .then_some(ProductShellControl::OpenMessages)
                            })
                            .or_else(|| {
                                launcher_layout.promoted_contact(slot).map(|contact_id| {
                                    ProductShellControl::MessageContact { contact_id }
                                })
                            }),
                        _ => Some(ProductShellControl::StartMeeting),
                    };
                    if let Some(control) = control {
                        shell.send(control).map_err(anyhow::Error::msg)?;
                    }
                }
                Err(RecvTimeoutError::Timeout)
            }
            Ok(HoldEvent::Started { target }) => {
                if launcher_open {
                    overlay.set(OverlayStatus::Hidden)?;
                }
                launcher_open = false;
                hotkey.set_launcher_open(false)?;
                if runtime.state() == RuntimeState::Idle {
                    launcher_recording = false;
                }
                Ok(HoldEvent::Started { target })
            }
            event => event,
        };
        match hotkey_event {
            Ok(HoldEvent::Started {
                target: activation_target,
            }) => {
                let release_received_at = activation_stops_recording(
                    launcher_recording,
                    settings.interaction.recording_mode,
                    runtime.state(),
                )
                .then(Instant::now);
                if let (Some(released_at), Some(id)) = (release_received_at, runtime.active_id()) {
                    log_release_received(id, released_at, "shortcut_toggle");
                }
                // Only the activation the voice-note key produced is routed.
                let routed = routed_voice.take();
                if runtime.state() == RuntimeState::Idle {
                    dictation_context = match DictationContext::for_target(
                        activation_target,
                        &persistence,
                        &settings,
                        verified_variant,
                    ) {
                        Ok(context) => context,
                        Err(error) => {
                            eprintln!(
                                "dictation_id=0 state=Idle event=dictation_context_rejected error={error}"
                            );
                            show_shell_status(
                                &overlay,
                                &tray,
                                OverlayStatus::Error,
                                TrayStatus::Error,
                            );
                            continue 'event_loop;
                        }
                    };
                    dictation_context.investigation = routed;
                    if let Some(reason) = dictation_context.activation_block {
                        eprintln!(
                            "dictation_id=0 state=Idle event=activation_blocked reason={}",
                            reason.label()
                        );
                        show_shell_status(&overlay, &tray, OverlayStatus::Error, TrayStatus::Error);
                        if let Some(shell) = product_shell.as_ref() {
                            let _ = shell.send(ProductShellControl::ActivationBlocked(
                                reason.message().to_owned(),
                            ));
                        }
                        continue 'event_loop;
                    }
                    runtime.configure_next_dictation(
                        dictation_context.language.clone(),
                        dictation_context.runtime_formatting,
                        settings.recognition.minimum_rms,
                    )?;
                }
                if release_received_at.is_none()
                    && runtime.state() == RuntimeState::Idle
                    && active_dictation_activity.is_none()
                {
                    match workloads.try_begin(RuntimeActivityKind::Dictation) {
                        Ok(lease) => active_dictation_activity = Some(lease),
                        Err(error) => {
                            eprintln!(
                                "dictation_id=0 state=Idle event=activation_blocked reason=performance_lane error={error}"
                            );
                            show_shell_status(
                                &overlay,
                                &tray,
                                OverlayStatus::Error,
                                TrayStatus::Error,
                            );
                            continue 'event_loop;
                        }
                    }
                }
                let notices = {
                    let mut io = ProductionIo {
                        overlay: &overlay,
                        tray: &tray,
                        worker: &worker,
                        microphone: effective_microphone.as_deref(),
                        context: &dictation_context,
                        capture: &capture,
                        released_at: release_received_at,
                    };
                    let action = if let Some(released_at) = release_received_at {
                        runtime.hold_ended_at(released_at, &mut io)
                    } else {
                        runtime.hold_started(activation_target, &mut io)
                    };
                    match action {
                        Ok(notices) => notices,
                        Err(error) => break 'event_loop Err(error.into()),
                    }
                };
                report_notices(notices);
            }
            Ok(HoldEvent::Ended) => {
                // This is the user-observable release boundary. Capture it
                // before stopping/resampling the recording so telemetry
                // includes all finalization work.
                if !release_stops_recording(launcher_recording, settings.interaction.recording_mode)
                {
                    continue 'event_loop;
                }
                let released_at = Instant::now();
                if let Some(id) = runtime.active_id() {
                    log_release_received(id, released_at, "shortcut_release");
                }
                let notices = {
                    let mut io = ProductionIo {
                        overlay: &overlay,
                        tray: &tray,
                        worker: &worker,
                        microphone: effective_microphone.as_deref(),
                        context: &dictation_context,
                        capture: &capture,
                        released_at: Some(released_at),
                    };
                    match runtime.hold_ended_at(released_at, &mut io) {
                        Ok(notices) => notices,
                        Err(error) => break 'event_loop Err(error.into()),
                    }
                };
                report_notices(notices);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Ok(
                HoldEvent::LauncherRequested { .. }
                | HoldEvent::LauncherDictate { .. }
                | HoldEvent::LauncherMeetings
                | HoldEvent::LauncherAction(_)
                | HoldEvent::LauncherContacts
                | HoldEvent::LauncherContact(_)
                | HoldEvent::LauncherInvestigations
                | HoldEvent::LauncherInvestigation { .. }
                | HoldEvent::LauncherTreePanel(_)
                | HoldEvent::LauncherTreeKey { .. }
                | HoldEvent::LauncherTreeBack
                | HoldEvent::LauncherDismissed,
            ) => unreachable!("launcher events are normalized above"),
            Err(RecvTimeoutError::Disconnected) => {
                break Err(anyhow!("the global hotkey thread stopped unexpectedly"));
            }
        }

        hotkey.set_dictation_busy(runtime.state() != RuntimeState::Idle);

        match poll_shell_events(
            &tray,
            &overlay,
            ShellPoll {
                product_shell: product_shell.as_ref(),
                settings_window: &mut settings_window,
                history_window: &mut history_window,
                lexicon_window: &mut lexicon_window,
                profile_window: &mut profile_window,
                model_download: &mut model_download,
                settings_store: &settings_store,
                settings: &mut settings,
                effective_model: &model,
                loaded_whisper: worker.readiness(),
                persistence: Some(&persistence),
            },
        ) {
            Ok(ShellAction::Quit) => break Ok(()),
            Ok(ShellAction::Restart) => {
                restart_requested = true;
                break Ok(());
            }
            Ok(ShellAction::Resume) => {
                if let Err(error) = recover_runtime_after_resume(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    &mut incremental,
                    effective_microphone.as_deref(),
                    &dictation_context,
                    &capture,
                ) {
                    break Err(error);
                }
                if runtime.is_clean_idle() {
                    active_dictation_activity.take();
                }
                hotkey.set_dictation_busy(runtime.state() != RuntimeState::Idle);
                continue 'event_loop;
            }
            Ok(ShellAction::TestDictation) => {
                handle_test_dictation(
                    &mut runtime,
                    &overlay,
                    &tray,
                    &worker,
                    effective_microphone.as_deref(),
                    &mut dictation_context,
                    &settings,
                    &persistence,
                    &capture,
                    &workloads,
                    &mut active_dictation_activity,
                )?;
            }
            Ok(ShellAction::ReloadAliases) => {
                worker.reload_aliases(
                    persistence
                        .lexicon()
                        .list()
                        .context("failed to reload the personal lexicon")?,
                )?;
            }
            Ok(ShellAction::ReviewReplace(text)) => {
                handle_review_replace(last_dictation.as_mut(), &text, product_shell.as_ref());
            }
            Ok(ShellAction::LiveSettings { formatting }) => {
                effective_microphone = resolve_effective_microphone(&settings);
                if formatting
                    && let Err(error) = apply_live_formatting(
                        &settings,
                        &worker,
                        &runtime,
                        &mut dictation_context,
                        verified_variant,
                    )
                {
                    record_lifecycle(
                        lifecycle.as_ref(),
                        &format!(
                            "event=live_formatting_failed recovery=restart error=\"{}\"",
                            error_chain(&error)
                        ),
                    );
                    restart_requested = true;
                    break Ok(());
                }
            }
            Ok(ShellAction::Continue) => {}
            Err(error) => break Err(error),
        }

        loop {
            match worker.results.try_recv() {
                Ok(WorkerEvent::PartialCompleted {
                    id,
                    sequence,
                    succeeded,
                    committed_through,
                    repair_from,
                    recognized_speech,
                    compute_time,
                    audio_duration,
                }) => {
                    incremental.partial_completed(
                        id,
                        sequence,
                        succeeded,
                        repair_from.map(canonical_duration),
                    );
                    if succeeded
                        && runtime.active_id() == Some(id)
                        && runtime.state() == RuntimeState::Listening
                        && let Some(recording) = runtime.active_recording_mut()
                    {
                        if recognized_speech {
                            recording.mark_recognized_speech();
                        }
                        // Keep a bounded repair overlap, but reclaim everything
                        // older only after the worker owns committed text.
                        if let Some(frontier) = committed_through
                            && let Err(error) = recording.discard_before(
                                frontier.saturating_sub(ACCURATE_REPAIR_OVERLAP_SAMPLES),
                            )
                        {
                            incremental.retry(id);
                            eprintln!(
                                "dictation_id={} state=Listening event=rolling_audio_reclaim_failed error={error}",
                                id.0
                            );
                        }
                    }
                    eprintln!(
                        "dictation_id={} state={:?} event=incremental_partial_completed sequence={} success={} audio_ms={} partial_compute_ms={}",
                        id.0,
                        runtime.state(),
                        sequence,
                        succeeded,
                        audio_duration.as_millis(),
                        compute_time.as_millis()
                    );
                }
                Ok(WorkerEvent::LivePreview { id, text }) => {
                    if settings.interaction.show_live_text
                        && runtime.active_id() == Some(id)
                        && matches!(
                            runtime.state(),
                            RuntimeState::Listening | RuntimeState::FinalizingAudio
                        )
                    {
                        let _ = overlay.set_live_text(Some(&text));
                    }
                }
                Ok(WorkerEvent::InstantCommitted {
                    id,
                    committed_through,
                }) => {
                    if runtime.active_id() == Some(id)
                        && runtime.state() == RuntimeState::Listening
                        && let Some(recording) = runtime.active_recording_mut()
                        && let Err(error) = recording.discard_before(committed_through)
                    {
                        instant_pump.degraded = true;
                        worker.degrade_instant(id);
                        eprintln!(
                            "dictation_id={} state=Listening event=instant_audio_reclaim_failed frontier={} error={error}",
                            id.0, committed_through
                        );
                    }
                }
                Ok(WorkerEvent::InstantDegraded { id, reason }) => {
                    if runtime.active_id() == Some(id) && runtime.state() == RuntimeState::Listening
                    {
                        if let Some(recording) = runtime.active_recording_mut() {
                            recording.mark_auto_stopped();
                        }
                        let stopped_at = Instant::now();
                        eprintln!(
                            "uptime_ms={} dictation_id={} state=FinalizingAudio event=automatic_safe_stop auto_stopped=true reason=instant_{}",
                            monotonic_uptime_ms(),
                            id.0,
                            reason
                        );
                        let notices = {
                            let mut io = ProductionIo {
                                overlay: &overlay,
                                tray: &tray,
                                worker: &worker,
                                microphone: effective_microphone.as_deref(),
                                context: &dictation_context,
                                capture: &capture,
                                released_at: Some(stopped_at),
                            };
                            match runtime.hold_ended_at(stopped_at, &mut io) {
                                Ok(notices) => notices,
                                Err(error) => break 'event_loop Err(error.into()),
                            }
                        };
                        report_notices(notices);
                    }
                }
                Ok(WorkerEvent::CleanupStarted { id }) => {
                    let notices = {
                        let mut io = ProductionIo {
                            overlay: &overlay,
                            tray: &tray,
                            worker: &worker,
                            microphone: effective_microphone.as_deref(),
                            context: &dictation_context,
                            capture: &capture,
                            released_at: None,
                        };
                        match runtime.cleanup_started(id, &mut io) {
                            Ok(notices) => notices,
                            Err(error) => break 'event_loop Err(error.into()),
                        }
                    };
                    report_notices(notices);
                }
                Ok(WorkerEvent::Completed(completed)) => {
                    let completed = *completed;
                    let is_current = runtime.pending_id() == Some(completed.id);
                    let mut processed_for_history = None;
                    let mut history_changed = false;
                    let result = completed.result.map(|processed| {
                        if is_current {
                            if let Some(lifecycle) = processed.lifecycle {
                                eprintln!(
                                    "uptime_ms={} dictation_id={} state=Cleaning event=worker_completed release_to_worker_ms={} audio_finalize_ms={} worker_queue_ms={}",
                                    monotonic_uptime_ms(),
                                    completed.id.0,
                                    lifecycle
                                        .worker_completed_at
                                        .saturating_duration_since(lifecycle.release.released_at)
                                        .as_millis(),
                                    lifecycle.release.audio_finalization_time().as_millis(),
                                    lifecycle
                                        .worker_started_at
                                        .saturating_duration_since(
                                            lifecycle.release.audio_finalized_at,
                                        )
                                        .as_millis()
                                );
                            }
                            let transcript = processed.transcript.clone();
                            processed_for_history = Some(processed);
                            transcript
                        } else {
                            processed.transcript
                        }
                    });
                    let insertion_target = runtime.active_target().copied();
                    let formatting_note = processed_for_history
                        .as_ref()
                        .and_then(|processed| formatting_fallback_note(&processed.warnings));
                    let routed = dictation_context.investigation.filter(|_| is_current);
                    if processed_for_history.is_some() {
                        // Posted before the result status, so the Inserted
                        // pill is laid out with the note and Expand button.
                        let _ = overlay.set_note(formatting_note);
                        let _ = overlay.offer_expand(
                            REVIEW_PANEL_AVAILABLE && product_shell.is_some() && routed.is_none(),
                        );
                    }
                    let insertion_started_at = Instant::now();
                    let notices = {
                        let mut io = ProductionIo {
                            overlay: &overlay,
                            tray: &tray,
                            worker: &worker,
                            microphone: effective_microphone.as_deref(),
                            context: &dictation_context,
                            capture: &capture,
                            released_at: None,
                        };
                        match runtime.transcription_completed(completed.id, result, &mut io) {
                            Ok(notices) => notices,
                            Err(error) => break 'event_loop Err(error.into()),
                        }
                    };
                    let insertion_completed_at = Instant::now();
                    if let (Some(investigation_id), Some(processed)) =
                        (routed, processed_for_history.as_ref())
                    {
                        // A launcher voice note: the shell files the text and
                        // confirms it; no paste, history entry or review.
                        let outcome = terminal_outcome(&notices);
                        if outcome.is_success() {
                            // The shell's toast replaces the Inserted pill.
                            let _ = overlay.set(OverlayStatus::Hidden);
                            worker.recovery.discard(completed.id.0);
                            if let Some(shell) = product_shell.as_ref() {
                                let _ = shell.send(ProductShellControl::Investigation(
                                    InvestigationRequest::VoiceNote {
                                        investigation_id,
                                        text: text_for_insertion(
                                            dictation_context.runtime_formatting,
                                            &processed.transcript.text,
                                        ),
                                    },
                                ));
                            }
                        } else {
                            record_terminal_failure(completed.id, outcome);
                            worker.recovery.interrupted(completed.id.0);
                        }
                    } else if is_current && let Some(processed) = processed_for_history.as_ref() {
                        let outcome = terminal_outcome(&notices);
                        if outcome.is_success() {
                            last_dictation = Some(LastDictation {
                                text: text_for_insertion(
                                    dictation_context.runtime_formatting,
                                    &processed.transcript.text,
                                ),
                                target: insertion_target
                                    .filter(|_| outcome == TerminalOutcome::Inserted),
                                strength: settings.formatting.strength,
                                custom_instructions: settings
                                    .formatting
                                    .custom_instructions
                                    .as_deref()
                                    .map(|text| {
                                        phorminx_app::prompts::resolve_with(&persistence, text).text
                                    }),
                                formatting_note: formatting_summary(&processed.warnings),
                            });
                            worker.recovery.discard(completed.id.0);
                            if let Some(lifecycle) = processed.lifecycle {
                                eprintln!(
                                    "uptime_ms={} dictation_id={} state=Inserting event=release_terminal outcome={} release_to_insert_ms={} insertion_ms={}",
                                    monotonic_uptime_ms(),
                                    completed.id.0,
                                    outcome.label(),
                                    insertion_completed_at
                                        .saturating_duration_since(lifecycle.release.released_at)
                                        .as_millis(),
                                    insertion_completed_at
                                        .saturating_duration_since(insertion_started_at)
                                        .as_millis()
                                );
                            }
                            match persist_transcript(
                                &persistence,
                                processed,
                                insertion_started_at,
                                insertion_completed_at,
                            ) {
                                Ok(inserted) => history_changed = inserted,
                                Err(error) => {
                                    eprintln!(
                                        "dictation_id={} state=Cleaning event=history_write_failed error={error}",
                                        completed.id.0
                                    );
                                }
                            }
                        } else {
                            record_terminal_failure(completed.id, outcome);
                            worker.recovery.interrupted(completed.id.0);
                        }
                    }
                    report_notices(notices);
                    if history_changed && let Some(shell) = product_shell.as_ref() {
                        let _ = shell.send(ProductShellControl::Refresh);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    let notices = {
                        let mut io = ProductionIo {
                            overlay: &overlay,
                            tray: &tray,
                            worker: &worker,
                            microphone: effective_microphone.as_deref(),
                            context: &dictation_context,
                            capture: &capture,
                            released_at: None,
                        };
                        match runtime.worker_disconnected(&mut io) {
                            Ok(notices) => notices,
                            Err(error) => break 'event_loop Err(error.into()),
                        }
                    };
                    report_notices(notices);
                    break 'event_loop Err(anyhow!(
                        "the transcription worker stopped unexpectedly"
                    ));
                }
            }
        }

        while let Ok(event) = overlay.events().try_recv() {
            match event {
                OverlayEvent::ExpandRequested => {
                    if let (Some(last), Some(shell)) =
                        (last_dictation.as_ref(), product_shell.as_ref())
                    {
                        let _ = shell.send(ProductShellControl::OpenReview(Box::new(last.seed())));
                    }
                }
            }
        }

        // Worker ownership ACKs must win over resource-pressure observation.
        // Otherwise an ACK already queued at the exact rolling-buffer boundary
        // can lose to an avoidable automatic backlog stop.
        auto_stop_failed_capture(
            &mut runtime,
            &overlay,
            &tray,
            &worker,
            effective_microphone.as_deref(),
            &dictation_context,
            &capture,
        )?;

        match settings.recognition.mode {
            RecognitionMode::Accurate => poll_incremental_transcription(
                &runtime,
                &mut incremental,
                &worker,
                &dictation_context.language,
                runtime.minimum_rms(),
            ),
            RecognitionMode::Instant => {
                poll_instant_transcription(&mut runtime, &mut instant_pump, &worker)
            }
        }
        if runtime.is_clean_idle() {
            active_dictation_activity.take();
        }
        let shell_status = runtime_shell_status(runtime.state());
        hotkey.set_dictation_busy(runtime.state() != RuntimeState::Idle);
        if shell_status != last_shell_status {
            if let Some(shell) = product_shell.as_ref() {
                let _ = shell.send(ProductShellControl::SetRuntimeStatus(shell_status));
            }
            last_shell_status = shell_status;
        }
    };

    println!("Shutting down Phorminx.");
    let mut final_error = run_result.err();
    let restart = RestartClaim::default();
    let watchdog = ShutdownWatchdog::arm(
        lifecycle.clone(),
        restart_requested.then(|| (settings_store.path().to_path_buf(), restart.clone())),
    );
    drop(runtime);
    if let Some(shell) = product_shell.take() {
        preserve_first_error(
            &mut final_error,
            shell.shutdown().map_err(|error| anyhow!(error)),
        );
    }
    if let Some(window) = history_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the history window"),
        );
    }
    if let Some(window) = lexicon_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the lexicon window"),
        );
    }
    if let Some(window) = profile_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the profile window"),
        );
    }
    if let Some(window) = settings_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the settings window"),
        );
    }
    if let Some(download) = model_download {
        preserve_first_error(
            &mut final_error,
            download
                .shutdown()
                .context("failed to stop the model download"),
        );
    }
    preserve_first_error(
        &mut final_error,
        hotkey
            .shutdown()
            .context("failed to stop the global hotkey"),
    );
    preserve_first_error(
        &mut final_error,
        worker.shutdown().context("failed to stop transcription"),
    );
    preserve_first_error(
        &mut final_error,
        tray.shutdown().context("failed to stop the system tray"),
    );
    preserve_first_error(
        &mut final_error,
        overlay
            .shutdown()
            .context("failed to stop the status overlay"),
    );
    watchdog.disarm();
    finish_runtime_exit(
        lifecycle.as_ref(),
        restart_requested.then_some(&restart),
        final_error,
        instance,
        settings_store.path(),
    )
}

/// Ensures at most one replacement process is spawned, whether by the normal
/// exit path or by the shutdown watchdog.
#[derive(Clone, Default)]
struct RestartClaim(Arc<AtomicBool>);

impl RestartClaim {
    fn claim(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

/// Bounds post-loop cleanup. If a component hangs while stopping, a
/// requested restart is still spawned and this process exits.
struct ShutdownWatchdog {
    disarm: Option<Sender<()>>,
}

impl ShutdownWatchdog {
    fn arm(lifecycle: Option<LifecycleLog>, restart: Option<(PathBuf, RestartClaim)>) -> Self {
        Self::arm_with(SHUTDOWN_WATCHDOG, lifecycle, restart, |code| {
            std::process::exit(code)
        })
    }

    fn arm_with(
        timeout: Duration,
        lifecycle: Option<LifecycleLog>,
        restart: Option<(PathBuf, RestartClaim)>,
        exit: impl FnOnce(i32) + Send + 'static,
    ) -> Self {
        let (disarm, disarmed) = mpsc::channel::<()>();
        let spawned = thread::Builder::new()
            .name("phorminx-shutdown-watchdog".to_owned())
            .spawn(move || {
                if !matches!(
                    disarmed.recv_timeout(timeout),
                    Err(RecvTimeoutError::Timeout)
                ) {
                    return;
                }
                record_lifecycle(
                    lifecycle.as_ref(),
                    &format!(
                        "event=runtime_cleanup_timeout timeout_ms={} restart_requested={}",
                        timeout.as_millis(),
                        restart.is_some()
                    ),
                );
                let mut code = 1;
                if let Some((settings_path, claim)) = restart
                    && claim.claim()
                {
                    // The replacement waits for this process's instance slot,
                    // which Windows releases when the process exits below.
                    match restart_with_settings(&settings_path) {
                        Ok(pid) => {
                            code = 0;
                            record_lifecycle(
                                lifecycle.as_ref(),
                                &format!("event=runtime_restart_spawned pid={pid} by=watchdog"),
                            );
                        }
                        Err(error) => record_lifecycle(
                            lifecycle.as_ref(),
                            &format!(
                                "event=runtime_restart_failed by=watchdog error=\"{}\"",
                                error_chain(&error)
                            ),
                        ),
                    }
                }
                exit(code);
            });
        Self {
            disarm: spawned.ok().map(|_| disarm),
        }
    }

    fn disarm(mut self) {
        if let Some(disarm) = self.disarm.take() {
            let _ = disarm.send(());
        }
    }
}

/// Final step of every runtime exit. A requested restart is honoured even
/// when cleanup reported an error: that error is logged locally, and the user
/// gets their app back instead of a closed tray icon with no explanation.
fn finish_runtime_exit(
    lifecycle: Option<&LifecycleLog>,
    restart: Option<&RestartClaim>,
    final_error: Option<anyhow::Error>,
    instance: SingleInstance,
    settings_path: &Path,
) -> Result<()> {
    finish_runtime_exit_with(
        lifecycle,
        restart,
        final_error,
        move || drop(instance),
        || restart_with_settings(settings_path),
    )
}

fn finish_runtime_exit_with(
    lifecycle: Option<&LifecycleLog>,
    restart: Option<&RestartClaim>,
    mut final_error: Option<anyhow::Error>,
    release_instance: impl FnOnce(),
    spawn_replacement: impl FnOnce() -> Result<u32>,
) -> Result<()> {
    record_lifecycle(
        lifecycle,
        &format!(
            "event=runtime_exit restart_requested={} cleanup_error={}",
            restart.is_some(),
            final_error.is_some()
        ),
    );
    if let Some(error) = final_error.as_ref() {
        record_lifecycle(
            lifecycle,
            &format!("event=runtime_exit_error error=\"{}\"", error_chain(error)),
        );
    }
    let Some(restart) = restart else {
        return final_error.map_or(Ok(()), Err);
    };
    // The replacement process acquires this same mutex during startup. Release
    // our guard before spawning it so a settings restart cannot reject itself.
    release_instance();
    if !restart.claim() {
        return Ok(());
    }
    match spawn_replacement() {
        Ok(pid) => {
            record_lifecycle(
                lifecycle,
                &format!("event=runtime_restart_spawned pid={pid} by=exit"),
            );
            // The cleanup error is in the lifecycle log. Reporting it as a
            // fatal startup failure would cover the app that is reopening.
            Ok(())
        }
        Err(error) => {
            record_lifecycle(
                lifecycle,
                &format!(
                    "event=runtime_restart_failed by=exit error=\"{}\"",
                    error_chain(&error)
                ),
            );
            preserve_first_error(&mut final_error, Err(error));
            final_error.map_or(Ok(()), Err)
        }
    }
}

/// Time since launch at each startup step, so a slow open can be traced to
/// the step that caused it.
fn record_startup_phase(lifecycle: Option<&LifecycleLog>, started: Instant, phase: &str) {
    record_lifecycle(
        lifecycle,
        &format!(
            "event=startup_phase phase={phase} ms={}",
            started.elapsed().as_millis()
        ),
    );
}

fn record_lifecycle(lifecycle: Option<&LifecycleLog>, event: &str) {
    eprintln!("{event}");
    if let Some(log) = lifecycle {
        log.record(event);
    }
}

/// The last successful dictation, kept for the review panel.
struct LastDictation {
    /// Exactly what was inserted or put on the clipboard.
    text: String,
    /// Set only when the text was pasted into a control Replace can update.
    target: Option<TargetSnapshot>,
    strength: FormattingStrength,
    custom_instructions: Option<String>,
    formatting_note: Option<String>,
}

impl LastDictation {
    fn seed(&self) -> ReviewSeed {
        ReviewSeed {
            text: self.text.clone(),
            can_replace: self.target.is_some(),
            strength: self.strength,
            custom_instructions: self.custom_instructions.clone(),
            formatting_note: self.formatting_note.clone(),
        }
    }
}

/// Replaces the last pasted text only when it is still there, unchanged and
/// unambiguous; otherwise the new text goes to the clipboard instead.
fn handle_review_replace(
    last: Option<&mut LastDictation>,
    replacement: &str,
    shell: Option<&ProductShell>,
) {
    let (notice, replaced) = match last {
        None => ("There is no recent dictation to replace.".to_owned(), false),
        Some(last) => match last.target {
            None => (
                copy_instead(
                    replacement,
                    "This dictation was not pasted into an editable field.",
                ),
                false,
            ),
            Some(target) => match replace_inserted_text(target, &last.text, replacement) {
                ReplaceOutcome::Replaced => {
                    last.text = replacement.to_owned();
                    ("Replaced the pasted text.".to_owned(), true)
                }
                ReplaceOutcome::TextChanged => (
                    copy_instead(
                        replacement,
                        "The pasted text was edited since, so it was left alone.",
                    ),
                    false,
                ),
                ReplaceOutcome::TargetUnavailable => (
                    copy_instead(replacement, "That window is no longer available."),
                    false,
                ),
            },
        },
    };
    eprintln!("dictation_id=0 state=Idle event=review_replace replaced={replaced}");
    if let Some(shell) = shell {
        let _ = shell.send(ProductShellControl::ReviewResult {
            notice,
            replaced_text: replaced.then(|| replacement.to_owned()),
        });
    }
}

fn copy_instead(text: &str, reason: &str) -> String {
    match copy_and_maybe_paste(None, text) {
        Ok(_) => format!("{reason} The new text was copied instead."),
        Err(_) => format!("{reason} Copy the new text manually."),
    }
}

fn resolve_effective_microphone(settings: &Settings) -> Option<String> {
    match settings.recognition.microphone.as_deref() {
        Some(selected)
            if input_devices()
                .map(|devices| devices.iter().any(|device| device.name == selected))
                .unwrap_or(false) =>
        {
            Some(selected.to_owned())
        }
        Some(_) => {
            eprintln!(
                "dictation_id=0 state=Starting event=saved_microphone_unavailable recovery=windows_default"
            );
            None
        }
        None => None,
    }
}

/// Copies the saved fields that the running process reads live. Recognition
/// fields other than speech level and microphone need a restart and are
/// deliberately left untouched here.
fn apply_live_preferences(settings: &mut Settings, persisted: Settings, formatting: bool) {
    settings.interaction = persisted.interaction;
    settings.search = persisted.search;
    settings.appearance = persisted.appearance;
    settings.privacy = persisted.privacy;
    settings.startup = persisted.startup;
    settings.recognition.minimum_rms = persisted.recognition.minimum_rms;
    settings.recognition.microphone = persisted.recognition.microphone;
    if formatting {
        settings.formatting = persisted.formatting;
    }
}

/// Swaps AI formatting in the running worker. The next dictation picks up the
/// new settings; one already in flight finishes with the formatting it began.
fn apply_live_formatting(
    settings: &Settings,
    worker: &TranscriptionWorker,
    runtime: &AppRuntime<TargetSnapshot, ExtendedRecording>,
    dictation_context: &mut DictationContext,
    verified_variant: Option<AccurateModelVariant>,
) -> Result<()> {
    let formatting = WorkerFormatting::from_settings(settings)?;
    let context = DictationContext::global(settings, verified_variant)?;
    worker.reconfigure_formatting(formatting)?;
    if runtime.is_clean_idle() {
        *dictation_context = context;
    }
    Ok(())
}

fn prepare_effective_settings(settings: &mut Settings) -> Result<()> {
    settings
        .validate_and_normalize()
        .context("invalid effective settings")?;
    if let Err(error) = settings.ensure_runtime_supported() {
        if matches!(
            error,
            phorminx_app::settings::SettingsError::FormattingModelIdentityRequired
        ) {
            // Schema-five settings could name a mutable Ollama tag without an
            // immutable identity. Preserve the durable selection, but keep the
            // active process deterministic until the user explicitly re-trusts it.
            settings.formatting.strength = FormattingStrength::Light;
            eprintln!(
                "dictation_id=0 state=Starting event=ollama_identity_required recovery=settings"
            );
        } else {
            return Err(error).context("invalid effective formatting settings");
        }
    }
    Ok(())
}

fn runtime_shell_status(state: RuntimeState) -> UiRuntimeStatus {
    match state {
        RuntimeState::Starting => UiRuntimeStatus::Starting,
        RuntimeState::Idle | RuntimeState::Cancelled => UiRuntimeStatus::Ready,
        RuntimeState::Listening | RuntimeState::FinalizingAudio => UiRuntimeStatus::Listening,
        RuntimeState::Transcribing | RuntimeState::Normalizing => UiRuntimeStatus::Transcribing,
        RuntimeState::Cleaning | RuntimeState::ReadyToInsert => UiRuntimeStatus::Refining,
        RuntimeState::Inserting => UiRuntimeStatus::Inserted,
        RuntimeState::Faulted => UiRuntimeStatus::NeedsAttention,
    }
}

fn active_shell_vosk_probe(mode: RecognitionMode) -> UiVoskProbe {
    match mode {
        RecognitionMode::Instant => UiVoskProbe::ResidentReady,
        RecognitionMode::Accurate => UiVoskProbe::LayoutOnly,
    }
}

fn setup_shell_vosk_probe() -> UiVoskProbe {
    UiVoskProbe::FullValidation
}

/// The minimal "Repair Phorminx" window. It holds the process slot so the
/// reinstall helper can wait for this process to exit.
fn run_reinstall_mode(settings_path: Option<&Path>, instance: SingleInstance) -> Result<()> {
    let data_dir = settings_path
        .and_then(Path::parent)
        .context("the Phorminx data folder could not be found")?
        .to_path_buf();
    #[cfg(feature = "tauri-shell")]
    let result = phorminx_app::tauri_reinstall::run_reinstall_window(data_dir)
        .map_err(|error| anyhow!(error));
    #[cfg(not(feature = "tauri-shell"))]
    let result = {
        let _ = data_dir;
        Err(anyhow!("this build has no reinstall window"))
    };
    drop(instance);
    result
}

#[allow(clippy::too_many_arguments)]
fn run_setup_mode(
    overlay: StatusOverlay,
    tray: SystemTray,
    settings_store: SettingsStore,
    mut settings: Settings,
    model: PathBuf,
    shutting_down: Arc<AtomicBool>,
    instance: SingleInstance,
    lifecycle: Option<LifecycleLog>,
) -> Result<()> {
    show_shell_status(&overlay, &tray, OverlayStatus::Error, TrayStatus::Error);
    let database_path = settings_store
        .path()
        .parent()
        .context("settings path has no parent directory")?
        .join("phorminx.db");
    let mut product_shell = Some(
        ProductShell::start(
            settings_store.clone(),
            database_path,
            UiRoute::Setup,
            UiRuntimeStatus::NeedsAttention,
            setup_shell_vosk_probe(),
            true,
            None,
        )
        .map_err(|error| anyhow!(error))
        .context("failed to open first-run model setup")?,
    );
    let mut settings_window = None;
    let mut history_window = None;
    let mut lexicon_window = None;
    let mut profile_window = None;
    let mut model_download = None;
    let mut restart_requested = false;
    let run_result = loop {
        if shutting_down.load(Ordering::Acquire) {
            break Ok(());
        }
        match poll_shell_events(
            &tray,
            &overlay,
            ShellPoll {
                product_shell: product_shell.as_ref(),
                settings_window: &mut settings_window,
                history_window: &mut history_window,
                lexicon_window: &mut lexicon_window,
                profile_window: &mut profile_window,
                model_download: &mut model_download,
                settings_store: &settings_store,
                settings: &mut settings,
                effective_model: &model,
                loaded_whisper: None,
                persistence: None,
            },
        ) {
            Ok(ShellAction::Quit) => break Ok(()),
            Ok(ShellAction::Restart) => {
                restart_requested = true;
                break Ok(());
            }
            Ok(
                ShellAction::Continue
                | ShellAction::Resume
                | ShellAction::TestDictation
                | ShellAction::ReloadAliases
                | ShellAction::LiveSettings { .. }
                | ShellAction::ReviewReplace(_),
            ) => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(error) => break Err(error),
        }
    };

    let mut final_error = run_result.err();
    let restart = RestartClaim::default();
    let watchdog = ShutdownWatchdog::arm(
        lifecycle.clone(),
        restart_requested.then(|| (settings_store.path().to_path_buf(), restart.clone())),
    );
    if let Some(shell) = product_shell.take() {
        preserve_first_error(
            &mut final_error,
            shell.shutdown().map_err(|error| anyhow!(error)),
        );
    }
    if let Some(window) = history_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the history window"),
        );
    }
    if let Some(window) = lexicon_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the lexicon window"),
        );
    }
    if let Some(window) = profile_window {
        preserve_first_error(
            &mut final_error,
            window
                .shutdown()
                .context("failed to stop the profile window"),
        );
    }
    if let Some(window) = settings_window {
        preserve_first_error(
            &mut final_error,
            window.shutdown().context("failed to stop the setup window"),
        );
    }
    if let Some(download) = model_download {
        preserve_first_error(
            &mut final_error,
            download
                .shutdown()
                .context("failed to stop the model download"),
        );
    }
    preserve_first_error(
        &mut final_error,
        tray.shutdown().context("failed to stop the system tray"),
    );
    preserve_first_error(
        &mut final_error,
        overlay
            .shutdown()
            .context("failed to stop the status overlay"),
    );
    watchdog.disarm();
    finish_runtime_exit(
        lifecycle.as_ref(),
        restart_requested.then_some(&restart),
        final_error,
        instance,
        settings_store.path(),
    )
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ShellAction {
    Continue,
    Quit,
    Restart,
    Resume,
    TestDictation,
    ReloadAliases,
    /// Saved settings that the running process applies without a restart.
    LiveSettings {
        formatting: bool,
    },
    /// The review panel asked to replace the last pasted text.
    ReviewReplace(String),
}

/// Main-panel keys saved actions and messaging already show.
fn launcher_taken_keys(
    action_keys: &[u8],
    layout: &phorminx_app::launcher_messaging::LauncherLayout,
) -> Vec<u8> {
    action_keys
        .iter()
        .copied()
        .chain(layout.main_rows().into_iter().map(|(key, _)| key))
        .collect()
}

/// Tells the keyboard hook which investigations-panel keys act and which keep
/// the panel open, before the panel is shown.
fn publish_investigation_keys(
    hotkey: &GlobalHoldHotkey,
    launcher: &LauncherInvestigations,
    panel: InvestigationPanel,
) {
    let (keys, stay_open) = launcher.keys(panel);
    hotkey.set_investigation_panel_keys(&keys, &stay_open);
}

fn show_investigation_panel(
    hotkey: &GlobalHoldHotkey,
    overlay: &StatusOverlay,
    launcher: &LauncherInvestigations,
    panel: InvestigationPanel,
) -> Result<()> {
    publish_investigation_keys(hotkey, launcher, panel);
    overlay.set_launcher_panel(Some(phorminx_windows::LauncherPanel {
        title: launcher.title(panel),
        hint: launcher.hint(panel).to_owned(),
        rows: launcher.rows(panel),
        dimmed: Vec::new(),
    }))?;
    Ok(())
}

/// Tells the hook which keys the group panel at `path` answers to, then
/// shows it. False when that group is not on the launcher (any more).
fn show_tree_panel(
    hotkey: &GlobalHoldHotkey,
    overlay: &StatusOverlay,
    launcher: &LauncherView,
    path: &[u8],
) -> Result<bool> {
    let Some(panel) = launcher.panel(path) else {
        return Ok(false);
    };
    hotkey.set_tree_panel_keys(path, &panel.keys, &panel.stay);
    overlay.set_launcher_panel(Some(phorminx_windows::LauncherPanel {
        title: panel.title,
        hint: panel.hint,
        rows: panel.rows,
        dimmed: panel.dimmed,
    }))?;
    Ok(true)
}

/// What a live tree action asks the main window to do. A saved HTTP action
/// starts exactly like its own launcher key.
fn tree_control(
    fire: Fire,
    actions: &[phorminx_assistant::ActionConfig],
) -> Option<ProductShellControl> {
    match fire {
        Fire::Integration {
            app_id,
            app_name,
            action_id,
        } => Some(ProductShellControl::IntegrationTrigger {
            app_id,
            app_name,
            action_id,
        }),
        Fire::HttpAction { id } => actions
            .iter()
            .find(|action| action.id == id)
            .cloned()
            .map(ProductShellControl::TriggerAction),
    }
}

fn send_tree_control(shell: Option<&ProductShell>, control: ProductShellControl) -> Result<()> {
    match (shell, control) {
        (Some(shell), control) => shell.send(control).map_err(anyhow::Error::msg),
        // No main window: integration actions run anyway, without a toast.
        (None, control @ ProductShellControl::IntegrationTrigger { .. }) => {
            run_integration_trigger_quietly(control);
            Ok(())
        }
        (None, _) => Ok(()),
    }
}

/// Runs an integration action off the event loop when no shell can show
/// its outcome.
fn run_integration_trigger_quietly(request: ProductShellControl) {
    let ProductShellControl::IntegrationTrigger {
        app_id, action_id, ..
    } = request
    else {
        return;
    };
    let _ = thread::Builder::new()
        .name("phorminx-integration-trigger".into())
        .spawn(move || {
            if let Some(service) = phorminx_app::integrations::Service::try_global()
                && let Err(error) = service.trigger(&app_id, &action_id)
            {
                eprintln!("integration_trigger app={app_id} failed: {error}");
            }
        });
}

fn launcher_overlay_status(settings: &Settings) -> OverlayStatus {
    use phorminx_app::settings::AppearancePreference;
    let dark = match settings.appearance.theme {
        AppearancePreference::Dark => true,
        AppearancePreference::Light => false,
        AppearancePreference::System => phorminx_windows::system_apps_use_dark_theme(),
    };
    if dark {
        OverlayStatus::LauncherDark
    } else {
        OverlayStatus::LauncherLight
    }
}

fn activation_stops_recording(
    from_launcher: bool,
    direct_mode: RecordingMode,
    state: RuntimeState,
) -> bool {
    (from_launcher || direct_mode == RecordingMode::Toggle) && state == RuntimeState::Listening
}

fn release_stops_recording(from_launcher: bool, direct_mode: RecordingMode) -> bool {
    !from_launcher && direct_mode == RecordingMode::Hold
}

struct ShellPoll<'a> {
    product_shell: Option<&'a ProductShell>,
    settings_window: &'a mut Option<SettingsWindow>,
    history_window: &'a mut Option<HistoryWindow>,
    lexicon_window: &'a mut Option<LexiconWindow>,
    profile_window: &'a mut Option<ProfileWindow>,
    model_download: &'a mut Option<ModelDownload>,
    settings_store: &'a SettingsStore,
    settings: &'a mut Settings,
    effective_model: &'a Path,
    loaded_whisper: Option<&'a WhisperReadiness>,
    persistence: Option<&'a Persistence>,
}

fn poll_shell_events(
    tray: &SystemTray,
    overlay: &StatusOverlay,
    poll: ShellPoll<'_>,
) -> Result<ShellAction> {
    let ShellPoll {
        product_shell,
        settings_window,
        history_window,
        lexicon_window,
        profile_window,
        model_download,
        settings_store,
        settings,
        effective_model,
        loaded_whisper,
        persistence,
    } = poll;
    loop {
        match tray.events().try_recv() {
            Ok(TrayEvent::QuitRequested) => return Ok(ShellAction::Quit),
            Ok(TrayEvent::SystemResumed) => return Ok(ShellAction::Resume),
            Ok(TrayEvent::OpenSettings) => {
                if let Some(shell) = product_shell {
                    shell
                        .focus(UiRoute::Settings)
                        .map_err(|error| anyhow!(error))?;
                    continue;
                }
                if let Some(window) = settings_window {
                    window.focus().context("failed to focus settings")?;
                } else {
                    *settings_window = Some(
                        SettingsWindow::start(settings_form(
                            settings,
                            effective_model,
                            loaded_whisper,
                        ))
                        .context("failed to open settings")?,
                    );
                }
            }
            Ok(TrayEvent::OpenHistory) => {
                if let Some(shell) = product_shell {
                    shell
                        .focus(UiRoute::History)
                        .map_err(|error| anyhow!(error))?;
                    continue;
                }
                let Some(persistence) = persistence else {
                    show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    continue;
                };
                if let Some(window) = history_window {
                    window.focus().context("failed to focus history")?;
                } else {
                    let items = persistence
                        .history()
                        .recent(100)
                        .context("failed to load local history")?
                        .into_iter()
                        .map(|record| HistoryItem {
                            id: record.id,
                            created_label: format!(
                                "record {} · {}",
                                record.id, record.dictation.created_at_ms
                            ),
                            raw: record.dictation.raw_text,
                            normalized: record.dictation.normalized_text,
                            cleaned: record.dictation.cleaned_text,
                            selected: record.dictation.selected_output,
                        })
                        .collect();
                    *history_window =
                        Some(HistoryWindow::start(items).context("failed to open history")?);
                }
            }
            Ok(TrayEvent::OpenLexicon) => {
                if let Some(shell) = product_shell {
                    shell
                        .focus(UiRoute::Lexicon)
                        .map_err(|error| anyhow!(error))?;
                    continue;
                }
                let Some(persistence) = persistence else {
                    show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    continue;
                };
                if let Some(window) = lexicon_window {
                    window.focus().context("failed to focus personal lexicon")?;
                } else {
                    let items = persistence
                        .lexicon()
                        .list()
                        .context("failed to load the personal lexicon")?
                        .into_iter()
                        .map(|entry| LexiconItem {
                            id: entry.id,
                            canonical: entry.entry.canonical,
                            alias: entry.entry.alias,
                            language: entry.entry.language,
                            app_executable: entry.entry.app_executable,
                            case_policy: to_window_case_policy(entry.entry.case_policy),
                            enabled: entry.entry.enabled,
                        })
                        .collect();
                    *lexicon_window = Some(
                        LexiconWindow::start(items)
                            .context("failed to open the personal lexicon")?,
                    );
                }
            }
            Ok(TrayEvent::OpenProfiles) => {
                if let Some(shell) = product_shell {
                    shell
                        .focus(UiRoute::Profiles)
                        .map_err(|error| anyhow!(error))?;
                    continue;
                }
                let Some(persistence) = persistence else {
                    show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    continue;
                };
                if let Some(window) = profile_window {
                    window
                        .focus()
                        .context("failed to focus application profiles")?;
                } else {
                    let items = persistence
                        .app_profiles()
                        .list()
                        .context("failed to load application profiles")?
                        .into_iter()
                        .map(profile_item)
                        .collect();
                    *profile_window = Some(
                        ProfileWindow::start(items)
                            .context("failed to open application profiles")?,
                    );
                }
            }
            Err(TryRecvError::Empty) => break,
            Err(TryRecvError::Disconnected) => {
                return Err(anyhow!("the system tray thread stopped unexpectedly"));
            }
        }
    }

    if let Some(shell) = product_shell {
        loop {
            match shell.events().try_recv() {
                Ok(ProductShellEvent::ShortcutCapture(capturing)) => {
                    if capturing {
                        overlay.set(OverlayStatus::Hidden)?;
                    }
                }
                Ok(ProductShellEvent::TestDictation) => {
                    return Ok(ShellAction::TestDictation);
                }
                Ok(ProductShellEvent::ChangeWhisperModel(variant)) => {
                    if model_download.is_none() {
                        let directory = settings_store
                            .path()
                            .parent()
                            .context("the settings path has no parent directory")?
                            .join("models");
                        match ModelDownload::start_variant(&directory, variant) {
                            Ok(download) => *model_download = Some(download),
                            Err(error) => {
                                eprintln!("model_download_failed error={error}");
                                let _ = shell.send(ProductShellControl::ModelDownloadFailed);
                            }
                        }
                    }
                }
                Ok(ProductShellEvent::InstallVerifiedVoskAssets) => {
                    match install_verified_vosk_assets(settings_store) {
                        Ok(Some((runtime_path, model_path))) => {
                            settings.recognition.mode = RecognitionMode::Instant;
                            settings.recognition.language = "en".to_owned();
                            settings.recognition.instant_runtime_path = runtime_path;
                            settings.recognition.instant_model_path = model_path;
                            settings_store
                                .save(settings)
                                .context("failed to save verified Vosk asset paths")?;
                            return Ok(ShellAction::Restart);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            eprintln!(
                                "dictation_id=0 state=Setup event=vosk_verified_import_failed"
                            );
                            let _ = shell.send(ProductShellControl::VoskInstallFailed(format!(
                                "Verified Vosk import failed: {error}"
                            )));
                        }
                    }
                }
                Ok(ProductShellEvent::InstallVoskOnly) => match install_verified_vosk_assets(settings_store) {
                    Ok(Some((runtime_path, model_path))) => {
                        settings.recognition.instant_runtime_path = runtime_path;
                        settings.recognition.instant_model_path = model_path;
                        settings_store
                            .save(settings)
                            .context("failed to save verified Vosk asset paths")?;
                        let _ = shell.send(ProductShellControl::VoskInstalled);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        let _ = shell.send(ProductShellControl::VoskInstallFailed(format!(
                            "Verified Vosk import failed: {error}"
                        )));
                    }
                },
                Ok(ProductShellEvent::CancelWhisperModelDownload) => {
                    if let Some(download) = model_download.as_ref() {
                        download.cancel();
                    }
                }
                Ok(ProductShellEvent::RuntimeReloadRequested(mutation)) => match mutation {
                    UiMutation::SettingsSaved => return Ok(ShellAction::Restart),
                    UiMutation::FormattingSaved => {
                        let persisted = settings_store
                            .load()
                            .context("failed to reload formatting preferences")?;
                        apply_live_preferences(settings, persisted, true);
                        return Ok(ShellAction::LiveSettings { formatting: true });
                    }
                    UiMutation::ShortcutsSaved | UiMutation::SearchSaved => {
                        let persisted = settings_store
                            .load()
                            .context("failed to reload shortcut preferences")?;
                        apply_live_preferences(settings, persisted, false);
                        return Ok(ShellAction::LiveSettings { formatting: false });
                    }
                    UiMutation::LexiconSaved { .. }
                    | UiMutation::LexiconDeleted { .. }
                    | UiMutation::LexiconEnabled { .. } => {
                        return Ok(ShellAction::ReloadAliases);
                    }
                    UiMutation::HistoryCleared { .. }
                    | UiMutation::ProfileSaved { .. }
                    | UiMutation::ProfileDeleted { .. } => {}
                },
                Ok(ProductShellEvent::ApplyLaunchAtLogin(enabled)) => {
                    let executable = std::env::current_exe()
                        .context("failed to resolve the Phorminx executable")?;
                    if let Err(error) = set_launch_at_login(&executable, enabled) {
                        eprintln!("launch_at_login_update_failed error={error}");
                        // The UI bridge has already persisted the candidate. Restore only
                        // the external preference while preserving every other saved field.
                        let mut persisted = settings_store.load().context(
                            "failed to reload settings after startup registration failure",
                        )?;
                        persisted.startup.launch_at_login = settings.startup.launch_at_login;
                        settings_store
                            .save(&persisted)
                            .context("failed to restore launch-at-login preference")?;
                        show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    } else {
                        settings.startup.launch_at_login = enabled;
                    }
                }
                Ok(ProductShellEvent::QuitRequested) => return Ok(ShellAction::Quit),
                Ok(ProductShellEvent::ReviewReplace(text)) => {
                    return Ok(ShellAction::ReviewReplace(text));
                }
                Ok(ProductShellEvent::Hidden) => {}
                Ok(ProductShellEvent::Failed(message)) => {
                    eprintln!("product_shell_failed error={message}");
                    show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
    }

    let mut history_events = Vec::new();
    if let Some(window) = history_window.as_ref() {
        loop {
            match window.events().try_recv() {
                Ok(event) => history_events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !history_events
                        .iter()
                        .any(|event| matches!(event, HistoryWindowEvent::Closed))
                    {
                        history_events.push(HistoryWindowEvent::Closed);
                    }
                    break;
                }
            }
        }
    }
    for event in history_events {
        match event {
            HistoryWindowEvent::CopyRaw(text) | HistoryWindowEvent::CopySelected(text) => {
                copy_and_maybe_paste(None, &text)
                    .context("failed to copy the recovered transcript")?;
                show_shell_status(
                    overlay,
                    tray,
                    OverlayStatus::ClipboardReady,
                    TrayStatus::Ready,
                );
            }
            HistoryWindowEvent::ClearRequested => {
                if let Some(persistence) = persistence {
                    persistence
                        .history()
                        .clear()
                        .context("failed to clear local history")?;
                }
                if let Some(window) = history_window.take() {
                    window
                        .shutdown()
                        .context("failed to close cleared history")?;
                }
            }
            HistoryWindowEvent::Closed => {
                if let Some(window) = history_window.take() {
                    window
                        .shutdown()
                        .context("failed to join the history window")?;
                }
            }
        }
    }

    let mut profile_events = Vec::new();
    if let Some(window) = profile_window.as_ref() {
        loop {
            match window.events().try_recv() {
                Ok(event) => profile_events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !profile_events
                        .iter()
                        .any(|event| matches!(event, ProfileWindowEvent::Closed))
                    {
                        profile_events.push(ProfileWindowEvent::Closed);
                    }
                    break;
                }
            }
        }
    }
    for event in profile_events {
        match event {
            ProfileWindowEvent::Save(item) => {
                let Some(persistence) = persistence else {
                    continue;
                };
                match app_profile(item).and_then(|profile| {
                    let verified_variant = identify_pinned_model(effective_model)
                        .context("failed to verify the active Whisper model")?;
                    if profile.language.as_deref().is_some_and(|language| {
                        verified_variant.is_some_and(|variant| !variant.supports_language(language))
                    }) {
                        return Err(anyhow!(
                            "select a multilingual Whisper model before using this profile language"
                        ));
                    }
                    persistence
                        .app_profiles()
                        .upsert(&profile)
                        .context("application profile was rejected")
                }) {
                    Ok(()) => return Ok(ShellAction::Restart),
                    Err(error) => {
                        eprintln!(
                            "dictation_id=0 state=Idle event=profile_save_rejected error={error}"
                        );
                        show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    }
                }
            }
            ProfileWindowEvent::Delete(executable) => {
                let result = ExecutableIdentity::new(executable)
                    .context("invalid application profile executable")
                    .and_then(|identity| {
                        persistence
                            .context("application profiles are unavailable")?
                            .app_profiles()
                            .delete(&identity)
                            .context("failed to delete application profile")
                    });
                match result {
                    Ok(_) => return Ok(ShellAction::Restart),
                    Err(error) => {
                        eprintln!(
                            "dictation_id=0 state=Idle event=profile_delete_failed error={error}"
                        );
                        show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    }
                }
            }
            ProfileWindowEvent::Closed => {
                if let Some(window) = profile_window.take() {
                    window
                        .shutdown()
                        .context("failed to join the profile window")?;
                }
            }
        }
    }

    let mut lexicon_events = Vec::new();
    if let Some(window) = lexicon_window.as_ref() {
        loop {
            match window.events().try_recv() {
                Ok(event) => lexicon_events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !lexicon_events
                        .iter()
                        .any(|event| matches!(event, LexiconWindowEvent::Closed))
                    {
                        lexicon_events.push(LexiconWindowEvent::Closed);
                    }
                    break;
                }
            }
        }
    }
    for event in lexicon_events {
        match event {
            LexiconWindowEvent::Save(draft) => {
                let Some(persistence) = persistence else {
                    continue;
                };
                let entry = lexicon_entry(draft);
                let result = if let Some(id) = entry.0 {
                    persistence.lexicon().update(id, &entry.1).map(|_| ())
                } else {
                    persistence.lexicon().insert(&entry.1).map(|_| ())
                };
                if let Err(error) = result {
                    eprintln!(
                        "dictation_id=0 state=Idle event=lexicon_save_rejected error={error}"
                    );
                    show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                } else {
                    return Ok(ShellAction::Restart);
                }
            }
            LexiconWindowEvent::Delete(id) => {
                if let Some(persistence) = persistence {
                    match persistence.lexicon().delete(id) {
                        Ok(_) => return Ok(ShellAction::Restart),
                        Err(error) => {
                            eprintln!(
                                "dictation_id=0 state=Idle event=lexicon_delete_failed error={error}"
                            );
                            show_shell_status(
                                overlay,
                                tray,
                                OverlayStatus::Error,
                                TrayStatus::Error,
                            );
                        }
                    }
                }
            }
            LexiconWindowEvent::Closed => {
                if let Some(window) = lexicon_window.take() {
                    window
                        .shutdown()
                        .context("failed to join the lexicon window")?;
                }
            }
        }
    }

    let mut window_events = Vec::new();
    if let Some(window) = settings_window.as_ref() {
        loop {
            match window.events().try_recv() {
                Ok(event) => window_events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !window_events
                        .iter()
                        .any(|event| matches!(event, SettingsWindowEvent::Closed))
                    {
                        window_events.push(SettingsWindowEvent::Closed);
                    }
                    break;
                }
            }
        }
    }

    for event in window_events {
        match event {
            SettingsWindowEvent::Closed => {
                if let Some(window) = settings_window.take() {
                    window
                        .shutdown()
                        .context("failed to join the settings window")?;
                }
                if let Some(download) = model_download.take() {
                    download
                        .shutdown()
                        .context("failed to cancel the model download")?;
                }
            }
            SettingsWindowEvent::SaveAndRestart(form) => {
                let save_result = apply_settings_form(settings_store, settings, *form);
                match save_result {
                    Ok(()) => return Ok(ShellAction::Restart),
                    Err(error) => {
                        if let Some(window) = settings_window.as_ref() {
                            window
                                .show_error(user_safe_settings_error(&error))
                                .context("failed to display the settings error")?;
                        }
                        show_shell_status(overlay, tray, OverlayStatus::Error, TrayStatus::Error);
                    }
                }
            }
            SettingsWindowEvent::DownloadModel(variant) => {
                if model_download.is_some() {
                    if let Some(window) = settings_window.as_ref() {
                        window
                            .update_model(None, "Model download is already running".to_owned())
                            .context("failed to update download status")?;
                    }
                    continue;
                }
                let directory = settings_store
                    .path()
                    .parent()
                    .ok_or_else(|| anyhow!("the settings path has no parent directory"))?
                    .join("models");
                match ModelDownload::start_variant(&directory, from_window_accurate_model(variant))
                {
                    Ok(download) => {
                        *model_download = Some(download);
                        if let Some(window) = settings_window.as_ref() {
                            window
                                .update_model(
                                    None,
                                    "Starting verified model download...".to_owned(),
                                )
                                .context("failed to update download status")?;
                        }
                    }
                    Err(error) => {
                        if let Some(window) = settings_window.as_ref() {
                            window
                                .show_error(format!("Could not start the model download: {error}"))
                                .context("failed to display the download error")?;
                        }
                    }
                }
            }
        }
    }

    let mut download_events = Vec::new();
    if let Some(download) = model_download.as_ref() {
        loop {
            match download.events().try_recv() {
                Ok(event) => download_events.push(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if !download_events.iter().any(|event| {
                        matches!(
                            event,
                            ModelDownloadEvent::Completed { .. }
                                | ModelDownloadEvent::Cancelled
                                | ModelDownloadEvent::Failed(_)
                        )
                    }) {
                        download_events.push(ModelDownloadEvent::Failed(
                            "the model download thread stopped unexpectedly".to_owned(),
                        ));
                    }
                    break;
                }
            }
        }
    }

    let mut download_finished = false;
    for event in download_events {
        match event {
            ModelDownloadEvent::Progress { downloaded, total } => {
                let percent = downloaded.saturating_mul(100) / total.max(1);
                if let Some(shell) = product_shell {
                    let _ = shell.send(ProductShellControl::ModelDownloadProgress(percent));
                }
                if let Some(window) = settings_window.as_ref() {
                    window
                        .update_model(
                            None,
                            format!("Downloading and verifying model... {percent}%"),
                        )
                        .context("failed to update download progress")?;
                }
            }
            ModelDownloadEvent::Completed { path, variant } => {
                if let Some(shell) = product_shell {
                    let _ = shell.send(ProductShellControl::ModelDownloaded {
                        path: path.clone(),
                        variant,
                    });
                }
                if let Some(window) = settings_window.as_ref() {
                    let size = std::fs::metadata(&path)
                        .map(|metadata| metadata.len())
                        .unwrap_or(0);
                    window
                        .update_model(
                            Some(path.display().to_string()),
                            format!(
                                "Model downloaded and verified ({:.1} MiB)",
                                size as f64 / (1024.0 * 1024.0)
                            ),
                        )
                        .context("failed to show the downloaded model")?;
                }
                download_finished = true;
            }
            ModelDownloadEvent::Cancelled => {
                if let Some(shell) = product_shell {
                    let _ = shell.send(ProductShellControl::ModelDownloadFailed);
                }
                if let Some(window) = settings_window.as_ref() {
                    window
                        .update_model(None, "Model download cancelled".to_owned())
                        .context("failed to update download status")?;
                }
                download_finished = true;
            }
            ModelDownloadEvent::Failed(message) => {
                if let Some(shell) = product_shell {
                    let _ = shell.send(ProductShellControl::ModelDownloadFailed);
                }
                if let Some(window) = settings_window.as_ref() {
                    window
                        .update_model(None, "Model download failed".to_owned())
                        .context("failed to update download status")?;
                    window
                        .show_error(message)
                        .context("failed to display the download failure")?;
                }
                download_finished = true;
            }
        }
    }
    if download_finished && let Some(download) = model_download.take() {
        download
            .shutdown()
            .context("failed to join the model download")?;
    }

    Ok(ShellAction::Continue)
}

fn settings_form(
    settings: &Settings,
    effective_model: &Path,
    loaded_whisper: Option<&WhisperReadiness>,
) -> SettingsForm {
    let model_status = match (std::fs::metadata(effective_model), loaded_whisper) {
        (Ok(metadata), Some(loaded)) if metadata.is_file() => {
            let fallback = loaded
                .fallback_from
                .map(|backend| format!(" after {} fallback", backend.as_str()))
                .unwrap_or_default();
            format!(
                "Model loaded on {}{fallback} ({:.1} MiB)",
                loaded.backend.as_str(),
                metadata.len() as f64 / (1024.0 * 1024.0)
            )
        }
        (Ok(metadata), None) if metadata.is_file() => format!(
            "Model available but recognizer not loaded ({:.1} MiB)",
            metadata.len() as f64 / (1024.0 * 1024.0)
        ),
        (Ok(_), _) => "The selected model path is not a file".to_owned(),
        (Err(_), _) => "Model not found - choose a local .bin file".to_owned(),
    };
    let (microphones, microphone_status) = match input_devices() {
        Ok(devices) => {
            let selected_available = settings
                .recognition
                .microphone
                .as_ref()
                .is_none_or(|name| devices.iter().any(|device| &device.name == name));
            let status = if !selected_available {
                "Saved microphone is unavailable; dictation will recover to the Windows default"
                    .to_owned()
            } else if let Some(selected) = &settings.recognition.microphone {
                format!("Selected microphone ready: {selected}")
            } else {
                devices
                    .iter()
                    .find(|device| device.is_default)
                    .map(|device| format!("Windows default: {}", device.name))
                    .unwrap_or_else(|| {
                        if devices.is_empty() {
                            "No microphone input devices were found".to_owned()
                        } else {
                            format!(
                                "{} microphone(s) found; Windows has no default",
                                devices.len()
                            )
                        }
                    })
            };
            (
                devices.into_iter().map(|device| device.name).collect(),
                status,
            )
        }
        Err(error) => (Vec::new(), format!("Microphone check failed: {error}")),
    };
    let cancel = CancellationToken::new();
    let (mut ollama_models, ollama_status) = match production_ollama_client().discover(&cancel) {
        Ok(catalog) => {
            let names = catalog
                .models()
                .iter()
                .map(|model| model.name.to_string())
                .collect::<Vec<_>>();
            let status = if names.is_empty() {
                "Ollama is running but has no installed models".to_owned()
            } else {
                format!("Ollama ready: {} installed model(s)", names.len())
            };
            (names, status)
        }
        Err(error) => (
            Vec::new(),
            format!("Ollama unavailable; deterministic formatting remains ready ({error})"),
        ),
    };
    if let Some(selected) = &settings.formatting.ollama_model
        && !ollama_models.contains(selected)
    {
        ollama_models.push(selected.clone());
    }
    SettingsForm {
        recognition_mode: match settings.recognition.mode {
            RecognitionMode::Instant => SettingsRecognitionMode::Instant,
            RecognitionMode::Accurate => SettingsRecognitionMode::Accurate,
        },
        model_path: effective_model.display().to_string(),
        instant_model_path: settings
            .recognition
            .instant_model_path
            .display()
            .to_string(),
        instant_runtime_path: settings
            .recognition
            .instant_runtime_path
            .display()
            .to_string(),
        model_status,
        microphone_status,
        microphones,
        microphone: settings.recognition.microphone.clone(),
        model_download_labels: accurate_model_download_labels(),
        accurate_model: to_window_accurate_model(settings.recognition.accurate_model),
        accurate_backend: match settings.recognition.accurate_backend {
            AccurateBackendPreference::Auto => SettingsAccurateBackend::Auto,
            AccurateBackendPreference::Vulkan => SettingsAccurateBackend::Vulkan,
            AccurateBackendPreference::Cpu => SettingsAccurateBackend::Cpu,
        },
        language: settings.recognition.language.clone(),
        minimum_rms: settings.recognition.minimum_rms.to_string(),
        formatting: match settings.formatting.strength {
            FormattingStrength::Raw => SettingsFormatting::Raw,
            FormattingStrength::Light => SettingsFormatting::Light,
            FormattingStrength::Balanced => SettingsFormatting::Balanced,
            FormattingStrength::Strong => SettingsFormatting::Strong,
            FormattingStrength::Structured => SettingsFormatting::Structured,
            FormattingStrength::Custom => SettingsFormatting::Custom,
        },
        custom_instructions: settings
            .formatting
            .custom_instructions
            .clone()
            .unwrap_or_default(),
        ollama_models,
        ollama_model: settings.formatting.ollama_model.clone(),
        ollama_status,
        ollama_lifecycle: match settings.formatting.ollama_lifecycle {
            OllamaLifecycle::Instant => SettingsOllamaLifecycle::Instant,
            OllamaLifecycle::Balanced => SettingsOllamaLifecycle::Balanced,
            OllamaLifecycle::MemorySaver => SettingsOllamaLifecycle::MemorySaver,
        },
        recording_mode: match settings.interaction.recording_mode {
            RecordingMode::Hold => SettingsRecordingMode::Hold,
            RecordingMode::Toggle => SettingsRecordingMode::Toggle,
        },
        history_retention: match settings.privacy.history_retention {
            HistoryRetention::Disabled => SettingsHistoryRetention::Disabled,
            HistoryRetention::OneDay => SettingsHistoryRetention::OneDay,
            HistoryRetention::SevenDays => SettingsHistoryRetention::SevenDays,
            HistoryRetention::ThirtyDays => SettingsHistoryRetention::ThirtyDays,
            HistoryRetention::Indefinite => SettingsHistoryRetention::Indefinite,
        },
        launch_at_login: settings.startup.launch_at_login,
    }
}

fn accurate_model_download_labels() -> Vec<String> {
    [
        (AccurateModelVariant::TinyEnglish, "Tiny English"),
        (AccurateModelVariant::BaseEnglish, "Base English"),
        (AccurateModelVariant::TinyMultilingual, "Tiny Multilingual"),
        (AccurateModelVariant::BaseMultilingual, "Base Multilingual"),
        (AccurateModelVariant::LargeV3Turbo, "Large Turbo"),
    ]
    .into_iter()
    .map(|(variant, name)| {
        model_for_variant(variant).map_or_else(
            |_| format!("{name} download unavailable"),
            |model| {
                format!(
                    "Download {name} ({:.1} MiB)",
                    model.bytes as f64 / (1024.0 * 1024.0)
                )
            },
        )
    })
    .chain(std::iter::once(
        "Custom model: use Browse instead of download".to_owned(),
    ))
    .collect()
}

fn to_window_accurate_model(variant: AccurateModelVariant) -> SettingsAccurateModel {
    match variant {
        AccurateModelVariant::TinyEnglish => SettingsAccurateModel::TinyEnglish,
        AccurateModelVariant::BaseEnglish => SettingsAccurateModel::BaseEnglish,
        AccurateModelVariant::TinyMultilingual => SettingsAccurateModel::TinyMultilingual,
        AccurateModelVariant::BaseMultilingual => SettingsAccurateModel::BaseMultilingual,
        AccurateModelVariant::LargeV3Turbo => SettingsAccurateModel::LargeV3Turbo,
        AccurateModelVariant::Custom => SettingsAccurateModel::Custom,
    }
}

fn from_window_accurate_model(variant: SettingsAccurateModel) -> AccurateModelVariant {
    match variant {
        SettingsAccurateModel::TinyEnglish => AccurateModelVariant::TinyEnglish,
        SettingsAccurateModel::BaseEnglish => AccurateModelVariant::BaseEnglish,
        SettingsAccurateModel::TinyMultilingual => AccurateModelVariant::TinyMultilingual,
        SettingsAccurateModel::BaseMultilingual => AccurateModelVariant::BaseMultilingual,
        SettingsAccurateModel::LargeV3Turbo => AccurateModelVariant::LargeV3Turbo,
        SettingsAccurateModel::Custom => AccurateModelVariant::Custom,
    }
}

fn to_window_case_policy(policy: CasePolicy) -> LexiconCasePolicy {
    match policy {
        CasePolicy::PreserveInput => LexiconCasePolicy::PreserveInput,
        CasePolicy::UseCanonical => LexiconCasePolicy::UseCanonical,
        CasePolicy::Lowercase => LexiconCasePolicy::Lowercase,
        CasePolicy::Uppercase => LexiconCasePolicy::Uppercase,
    }
}

fn lexicon_entry(draft: LexiconDraft) -> (Option<i64>, NewLexiconEntry) {
    let case_policy = match draft.case_policy {
        LexiconCasePolicy::PreserveInput => CasePolicy::PreserveInput,
        LexiconCasePolicy::UseCanonical => CasePolicy::UseCanonical,
        LexiconCasePolicy::Lowercase => CasePolicy::Lowercase,
        LexiconCasePolicy::Uppercase => CasePolicy::Uppercase,
    };
    (
        draft.id,
        NewLexiconEntry {
            canonical: draft.canonical,
            alias: draft.alias,
            language: draft.language,
            app_executable: draft.app_executable,
            case_policy,
            enabled: draft.enabled,
        },
    )
}

fn profile_item(profile: AppProfile) -> ProfileItem {
    ProfileItem {
        executable: profile.executable.to_string(),
        formatting: match profile.formatting_style {
            FormattingStyle::Raw => ProfileFormatting::Raw,
            FormattingStyle::Light => ProfileFormatting::Light,
            FormattingStyle::Balanced => ProfileFormatting::Balanced,
            FormattingStyle::Strong => ProfileFormatting::Strong,
            FormattingStyle::Structured => ProfileFormatting::Structured,
            FormattingStyle::Custom => ProfileFormatting::Custom,
        },
        custom_instructions: profile.custom_instructions,
        language: profile.language,
        insertion: match profile.insertion_preference {
            InsertionPreference::Automatic => ProfileInsertion::Automatic,
            InsertionPreference::Direct => ProfileInsertion::Direct,
            InsertionPreference::Clipboard => ProfileInsertion::Clipboard,
        },
        deny: profile.deny,
    }
}

fn app_profile(item: ProfileItem) -> Result<AppProfile> {
    Ok(AppProfile {
        executable: ExecutableIdentity::new(item.executable)
            .context("Executable must be a basename such as code.exe")?,
        formatting_style: match item.formatting {
            ProfileFormatting::Raw => FormattingStyle::Raw,
            ProfileFormatting::Light => FormattingStyle::Light,
            ProfileFormatting::Balanced => FormattingStyle::Balanced,
            ProfileFormatting::Strong => FormattingStyle::Strong,
            ProfileFormatting::Structured => FormattingStyle::Structured,
            ProfileFormatting::Custom => FormattingStyle::Custom,
        },
        custom_instructions: item.custom_instructions,
        language: item.language,
        insertion_preference: match item.insertion {
            ProfileInsertion::Automatic => InsertionPreference::Automatic,
            ProfileInsertion::Direct => InsertionPreference::Direct,
            ProfileInsertion::Clipboard => InsertionPreference::Clipboard,
        },
        deny: item.deny,
    })
}

fn apply_settings_form(
    store: &SettingsStore,
    settings: &mut Settings,
    form: SettingsForm,
) -> Result<()> {
    let mut candidate = settings.clone();
    candidate.recognition.mode = match form.recognition_mode {
        SettingsRecognitionMode::Instant => RecognitionMode::Instant,
        SettingsRecognitionMode::Accurate => RecognitionMode::Accurate,
    };
    candidate.recognition.model_path = PathBuf::from(form.model_path.trim());
    candidate.recognition.instant_model_path = PathBuf::from(form.instant_model_path.trim());
    candidate.recognition.instant_runtime_path = PathBuf::from(form.instant_runtime_path.trim());
    candidate.recognition.accurate_model = from_window_accurate_model(form.accurate_model);
    candidate.recognition.accurate_backend = match form.accurate_backend {
        SettingsAccurateBackend::Auto => AccurateBackendPreference::Auto,
        SettingsAccurateBackend::Vulkan => AccurateBackendPreference::Vulkan,
        SettingsAccurateBackend::Cpu => AccurateBackendPreference::Cpu,
    };
    candidate.recognition.language = form.language;
    candidate.recognition.minimum_rms = form
        .minimum_rms
        .trim()
        .parse::<f32>()
        .context("Minimum speech level must be a number between 0 and 1")?;
    candidate.recognition.microphone = form.microphone;
    candidate.formatting.strength = match form.formatting {
        SettingsFormatting::Raw => FormattingStrength::Raw,
        SettingsFormatting::Light => FormattingStrength::Light,
        SettingsFormatting::Balanced => FormattingStrength::Balanced,
        SettingsFormatting::Strong => FormattingStrength::Strong,
        SettingsFormatting::Structured => FormattingStrength::Structured,
        SettingsFormatting::Custom => FormattingStrength::Custom,
    };
    candidate.formatting.custom_instructions = if form.custom_instructions.trim().is_empty() {
        None
    } else {
        Some(form.custom_instructions)
    };
    if candidate.formatting.ollama_model != form.ollama_model {
        candidate.formatting.ollama_model_identity = None;
    }
    candidate.formatting.ollama_model = form.ollama_model;
    candidate.formatting.ollama_lifecycle = match form.ollama_lifecycle {
        SettingsOllamaLifecycle::Instant => OllamaLifecycle::Instant,
        SettingsOllamaLifecycle::Balanced => OllamaLifecycle::Balanced,
        SettingsOllamaLifecycle::MemorySaver => OllamaLifecycle::MemorySaver,
    };
    candidate.interaction.recording_mode = match form.recording_mode {
        SettingsRecordingMode::Hold => RecordingMode::Hold,
        SettingsRecordingMode::Toggle => RecordingMode::Toggle,
    };
    candidate.privacy.history_retention = match form.history_retention {
        SettingsHistoryRetention::Disabled => HistoryRetention::Disabled,
        SettingsHistoryRetention::OneDay => HistoryRetention::OneDay,
        SettingsHistoryRetention::SevenDays => HistoryRetention::SevenDays,
        SettingsHistoryRetention::ThirtyDays => HistoryRetention::ThirtyDays,
        SettingsHistoryRetention::Indefinite => HistoryRetention::Indefinite,
    };
    candidate.startup.launch_at_login = form.launch_at_login;
    candidate.startup.onboarding_complete = true;
    candidate
        .validate_and_normalize()
        .context("The settings are not valid")?;
    verify_settings_model_selection(&mut candidate, || {
        production_ollama_client()
            .discover(&CancellationToken::new())
            .context("Local Ollama is unavailable. Start Ollama to verify a newly selected model; your existing settings have not been changed.")
    })?;
    candidate
        .ensure_runtime_supported()
        .context("This formatting profile is not ready")?;
    let resolved_model = store.resolve_model_path(&candidate.recognition.model_path);
    if candidate.recognition.mode == RecognitionMode::Accurate && !resolved_model.is_file() {
        return Err(anyhow!(
            "The selected Whisper model does not exist or is not a file."
        ));
    }
    store.save(&candidate).context("Could not write settings")?;
    if let Err(error) = std::env::current_exe()
        .context("Could not locate Phorminx for launch-at-login")
        .and_then(|executable| {
            set_launch_at_login(&executable, candidate.startup.launch_at_login)
                .context("Could not update launch-at-login")
        })
    {
        let _ = store.save(settings);
        return Err(error);
    }
    *settings = candidate;
    Ok(())
}

/// A saved identity is an explicit model selection, not a health check. Keep it
/// pinned while editing unrelated preferences offline; the worker independently
/// verifies the identity before it gives a transcript to Ollama.
fn verify_settings_model_selection(
    candidate: &mut Settings,
    discover: impl FnOnce() -> Result<phorminx_ollama::ModelCatalog>,
) -> Result<()> {
    if matches!(
        candidate.formatting.strength,
        FormattingStrength::Balanced
            | FormattingStrength::Strong
            | FormattingStrength::Structured
            | FormattingStrength::Custom
    ) && candidate.formatting.ollama_model_identity.is_none()
    {
        let selected = candidate
            .formatting
            .ollama_model
            .as_ref()
            .context("Select an installed local Ollama model")?;
        let policy = SelectionPolicy::exact(selected.clone())
            .context("The selected Ollama model name is invalid")?;
        let catalog = discover()?;
        let installed = catalog
            .select(&policy)
            .context("The selected Ollama model is not installed")?;
        let observed = OllamaModelIdentity::new(
            installed
                .digest
                .as_deref()
                .context("The selected Ollama model did not report a manifest digest")?,
            installed
                .size
                .context("The selected Ollama model did not report an exact size")?,
        )
        .context("The selected Ollama model reported an invalid identity")?;
        if let Some(expected) = &candidate.formatting.ollama_model_identity {
            if expected != &observed {
                return Err(anyhow!(
                    "The selected Ollama model changed after it was selected. Choose the model again before enabling AI formatting."
                ));
            }
        } else {
            candidate.formatting.ollama_model_identity = Some(observed);
        }
    }
    Ok(())
}

fn user_safe_settings_error(error: &anyhow::Error) -> String {
    error.to_string()
}

fn restart_with_settings(settings_path: &Path) -> Result<u32> {
    let executable = std::env::current_exe().context("failed to locate the Phorminx executable")?;
    let child = Command::new(executable)
        .args(restart_arguments(settings_path))
        .spawn()
        .context("failed to restart Phorminx")?;
    Ok(child.id())
}

fn restart_arguments(settings_path: &Path) -> Vec<std::ffi::OsString> {
    vec![
        "--config".into(),
        settings_path.as_os_str().to_owned(),
        "--restarted".into(),
    ]
}

fn preserve_first_error(first: &mut Option<anyhow::Error>, result: Result<()>) {
    if let Err(error) = result
        && first.is_none()
    {
        *first = Some(error);
    }
}

fn show_shell_status(
    overlay: &StatusOverlay,
    tray: &SystemTray,
    overlay_status: OverlayStatus,
    tray_status: TrayStatus,
) {
    show_status(overlay, overlay_status);
    if let Err(error) = tray.set_status(tray_status) {
        eprintln!("dictation_id=0 state=Tray event=status_update_failed error={error}");
    }
}

fn show_status(overlay: &StatusOverlay, status: OverlayStatus) {
    if let Err(error) = overlay.set(status) {
        eprintln!("dictation_id=0 state=Overlay event=status_update_failed error={error}");
    }
}

#[derive(Clone, Copy)]
struct FinalAudioStats {
    total_samples: u64,
    peak_retained_samples: u64,
    auto_stopped: bool,
}

enum FinalAudioSource {
    Pending {
        audio: DeferredCapturedAudio,
        stats: FinalAudioStats,
    },
    Short {
        clip: AudioClip,
        stats: FinalAudioStats,
    },
    Extended {
        audio: Box<ExtendedCapturedAudio>,
        stats: FinalAudioStats,
    },
}

impl FinalAudioSource {
    fn resolve(self) -> Result<Self, String> {
        match self {
            Self::Pending { audio, stats } => {
                let captured = audio.resolve().map_err(|error| error.to_string())?;
                let stats = FinalAudioStats {
                    total_samples: captured.total_samples(),
                    ..stats
                };
                if captured.is_extended() {
                    Ok(Self::Extended {
                        audio: Box::new(captured),
                        stats,
                    })
                } else {
                    Ok(Self::Short {
                        clip: captured
                            .into_short_clip()
                            .map_err(|error| error.to_string())?,
                        stats,
                    })
                }
            }
            resolved => Ok(resolved),
        }
    }

    fn stats(&self) -> FinalAudioStats {
        match self {
            Self::Pending { stats, .. }
            | Self::Short { stats, .. }
            | Self::Extended { stats, .. } => *stats,
        }
    }

    fn cleanup(self) -> Result<(), String> {
        match self {
            Self::Pending { .. } => Err("final audio did not resolve before cleanup".to_owned()),
            Self::Short { .. } => Ok(()),
            Self::Extended { audio, .. } => audio.cleanup().map_err(|error| error.to_string()),
        }
    }
}

fn require_audio_cleanup<T>(
    recognition: Result<T, String>,
    cleanup: Result<(), String>,
) -> Result<T, String> {
    match cleanup {
        Ok(()) => recognition,
        Err(cleanup_error) => Err(match recognition {
            Ok(_) => format!("encrypted audio scratch cleanup failed: {cleanup_error}"),
            Err(recognition_error) => format!(
                "transcription failed ({recognition_error}); encrypted audio scratch cleanup also failed ({cleanup_error})"
            ),
        }),
    }
}

fn sample_range_for_duration(start: Duration, end: Duration) -> Result<SampleRange, String> {
    SampleRange::new(canonical_sample(start), canonical_sample(end))
        .map_err(|error| error.to_string())
}

fn canonical_sample(duration: Duration) -> u64 {
    duration
        .as_secs()
        .saturating_mul(u64::from(WHISPER_SAMPLE_RATE))
        .saturating_add(
            u64::from(duration.subsec_nanos()).saturating_mul(u64::from(WHISPER_SAMPLE_RATE))
                / 1_000_000_000,
        )
}

fn canonical_duration(samples: u64) -> Duration {
    Duration::from_secs(samples / u64::from(WHISPER_SAMPLE_RATE)).saturating_add(
        Duration::from_nanos(
            (samples % u64::from(WHISPER_SAMPLE_RATE)).saturating_mul(1_000_000_000)
                / u64::from(WHISPER_SAMPLE_RATE),
        ),
    )
}

fn audio_span_to_clip(
    span: phorminx_session::AudioSpan,
) -> Result<AudioClip, phorminx_audio::CaptureError> {
    let mut guarded = span.into_samples();
    let samples = std::mem::take(&mut *guarded);
    AudioClip::new(samples, 16_000).map_err(phorminx_audio::CaptureError::Audio)
}

struct ProductionIo<'a> {
    overlay: &'a StatusOverlay,
    tray: &'a SystemTray,
    worker: &'a TranscriptionWorker,
    microphone: Option<&'a str>,
    context: &'a DictationContext,
    capture: &'a ExtendedCaptureFactory,
    released_at: Option<Instant>,
}

impl AppIo for ProductionIo<'_> {
    type Target = TargetSnapshot;
    type Recording = ExtendedRecording;
    type Audio = FinalAudioSource;
    type ClipboardReason = ClipboardOnlyReason;

    fn begin_recording(&mut self, id: DictationId) {
        let epoch = self
            .worker
            .recovery_policy
            .recovery()
            .eligibility_epoch()
            .ok()
            .flatten();
        self.worker.recovery.begin(id.0, epoch);
    }
    fn discard_recovery(&mut self, id: DictationId) {
        self.worker.recovery.discard(id.0);
    }

    fn start_recording(&mut self) -> Result<Self::Recording, String> {
        match self.capture.start_input(self.microphone) {
            Ok(recording) => Ok(recording),
            Err(selected_error) if self.microphone.is_some() => {
                eprintln!(
                    "dictation_id=0 state=Listening event=selected_microphone_failed recovery=windows_default"
                );
                self.capture.start_input(None).map_err(|fallback_error| {
                    format!(
                        "selected microphone failed ({selected_error}); Windows default recovery failed ({fallback_error})"
                    )
                })
            }
            Err(error) => Err(error.to_string()),
        }
    }

    fn finish_recording(
        &mut self,
        recording: Self::Recording,
    ) -> Result<FinishedAudio<FinalAudioSource>, String> {
        let progress = recording.progress();
        let auto_stopped = recording.was_auto_stopped();
        if let Some(fault) = progress.sticky_fault
            && !capture_fault_has_recoverable_audio(fault)
        {
            // Still drive the stopped pump through its bounded finalization
            // owner. This confirms or quarantines scratch cleanup instead of
            // abandoning the session at the first observed backend fault.
            if let Ok(captured) = recording.finalize() {
                captured.cleanup().map_err(|error| {
                    format!("{fault}; encrypted audio scratch cleanup also failed ({error})")
                })?;
            }
            return Err(fault.to_string());
        }
        let duration = progress.duration();
        if progress.storage == ExtendedStorageKind::Memory && progress.retained_from == 0 {
            let captured = recording.finalize().map_err(|error| error.to_string())?;
            let backend_warning_count = captured.backend_warning_count();
            let clip = captured
                .into_short_clip()
                .map_err(|error| error.to_string())?;
            let duration = clip.duration();
            let rms = clip.rms();
            return Ok(FinishedAudio {
                audio: FinalAudioSource::Short {
                    stats: FinalAudioStats {
                        total_samples: clip.samples.len() as u64,
                        peak_retained_samples: progress.peak_resident_samples,
                        auto_stopped,
                    },
                    clip,
                },
                duration,
                rms,
                peak_window_rms: progress.peak_window_rms(),
                recognized_speech: progress.recognized_speech,
                backend_warning_count,
            });
        }
        let rms = if progress.canonical_samples == 0 {
            0.0
        } else {
            progress.session_rms()
        };
        let backend_warning_count = progress.backend_warning_count;
        let audio = FinalAudioSource::Pending {
            audio: recording
                .defer_finalize()
                .map_err(|error| error.to_string())?,
            stats: FinalAudioStats {
                total_samples: progress.canonical_samples,
                peak_retained_samples: progress.peak_resident_samples,
                auto_stopped,
            },
        };
        Ok(FinishedAudio {
            audio,
            duration,
            rms,
            peak_window_rms: progress.peak_window_rms(),
            recognized_speech: progress.recognized_speech,
            backend_warning_count,
        })
    }

    fn submit_transcription(
        &mut self,
        id: DictationId,
        audio: FinalAudioSource,
        language: &str,
        audio_context: u32,
        timing: ReleaseTiming,
    ) -> Result<(), String> {
        self.worker
            .transcribe(TranscriptionRequest {
                id,
                released_at: self.released_at.unwrap_or_else(Instant::now),
                audio,
                language: language.to_owned(),
                audio_context,
                formatting: self.context.formatting.clone(),
                app_executable: self.context.app_executable.clone(),
                timing,
            })
            .map_err(|error| error.to_string())
    }

    fn insert(
        &mut self,
        target: Option<Self::Target>,
        text: &str,
    ) -> Result<InsertDisposition<Self::ClipboardReason>, String> {
        if self.context.investigation.is_some() {
            // A launcher voice note is filed by the shell; the focused app
            // and the clipboard stay untouched.
            return Ok(InsertDisposition::Pasted);
        }
        let target = if self.context.insertion_preference == InsertionPreference::Clipboard {
            None
        } else {
            target
        };
        copy_and_maybe_paste(target, text)
            .map(|outcome| match outcome {
                InsertionOutcome::Pasted => InsertDisposition::Pasted,
                InsertionOutcome::ClipboardOnly(reason) => InsertDisposition::ClipboardOnly(reason),
            })
            .map_err(|error| error.to_string())
    }

    fn show_status(&mut self, status: UiStatus) -> Result<(), String> {
        if status == UiStatus::Listening {
            // A new dictation: drop the previous live text, note and Expand.
            let _ = self.overlay.set_live_text(None);
            let _ = self.overlay.set_note(None);
            let _ = self.overlay.offer_expand(false);
        }
        let (overlay_status, tray_status) = match status {
            UiStatus::Ready => (OverlayStatus::Ready, TrayStatus::Ready),
            UiStatus::Listening => (OverlayStatus::Listening, TrayStatus::Listening),
            UiStatus::Transcribing => (OverlayStatus::Transcribing, TrayStatus::Transcribing),
            UiStatus::Cleaning => (OverlayStatus::Cleaning, TrayStatus::Cleaning),
            UiStatus::Inserted => (OverlayStatus::Inserted, TrayStatus::Ready),
            UiStatus::ClipboardReady => (OverlayStatus::ClipboardReady, TrayStatus::Ready),
            UiStatus::NoSpeech => (OverlayStatus::NoSpeech, TrayStatus::Ready),
            UiStatus::Error => (OverlayStatus::Error, TrayStatus::Error),
        };
        let overlay_result = self
            .overlay
            .set(overlay_status)
            .map_err(|error| error.to_string());
        let tray_result = self
            .tray
            .set_status(tray_status)
            .map_err(|error| error.to_string());
        overlay_result.and(tray_result)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutoStopReason {
    CaptureOverflow,
    DeviceLoss,
    Resampling,
    ScratchQuota,
    ScratchIntegrity,
    ScratchIo,
    CaptureWorker,
    SampleAccounting,
    RecognitionBacklog,
}

impl AutoStopReason {
    const fn label(self) -> &'static str {
        match self {
            Self::CaptureOverflow => "capture_overflow",
            Self::DeviceLoss => "device_loss",
            Self::Resampling => "resampling",
            Self::ScratchQuota => "scratch_quota",
            Self::ScratchIntegrity => "scratch_integrity",
            Self::ScratchIo => "scratch_io",
            Self::CaptureWorker => "capture_worker",
            Self::SampleAccounting => "sample_accounting",
            Self::RecognitionBacklog => "recognition_backlog",
        }
    }
}

fn auto_stop_reason(fault: ExtendedCaptureFault) -> Option<AutoStopReason> {
    match fault {
        ExtendedCaptureFault::CallbackOverflow => Some(AutoStopReason::CaptureOverflow),
        ExtendedCaptureFault::StreamFailed => Some(AutoStopReason::DeviceLoss),
        ExtendedCaptureFault::Resampling => Some(AutoStopReason::Resampling),
        ExtendedCaptureFault::SpoolQuota => Some(AutoStopReason::ScratchQuota),
        ExtendedCaptureFault::SpoolIntegrity => Some(AutoStopReason::ScratchIntegrity),
        ExtendedCaptureFault::SpoolIo => Some(AutoStopReason::ScratchIo),
        ExtendedCaptureFault::WorkerUnavailable
        | ExtendedCaptureFault::WorkerPanicked
        | ExtendedCaptureFault::FinalizationTimeout => Some(AutoStopReason::CaptureWorker),
        ExtendedCaptureFault::SampleAccountingOverflow => Some(AutoStopReason::SampleAccounting),
        ExtendedCaptureFault::UncommittedAudioBacklog => Some(AutoStopReason::RecognitionBacklog),
        ExtendedCaptureFault::InvalidConfiguration
        | ExtendedCaptureFault::InvalidSnapshot
        | ExtendedCaptureFault::FinalizerBusy => None,
    }
}

const fn capture_fault_has_recoverable_audio(fault: ExtendedCaptureFault) -> bool {
    matches!(fault, ExtendedCaptureFault::UncommittedAudioBacklog)
}

#[allow(clippy::too_many_arguments)]
fn auto_stop_failed_capture(
    runtime: &mut AppRuntime<TargetSnapshot, ExtendedRecording>,
    overlay: &StatusOverlay,
    tray: &SystemTray,
    worker: &TranscriptionWorker,
    microphone: Option<&str>,
    context: &DictationContext,
    capture: &ExtendedCaptureFactory,
) -> Result<()> {
    if runtime.state() != RuntimeState::Listening {
        return Ok(());
    }
    let Some((id, reason)) = runtime.active_id().zip(
        runtime
            .active_recording()
            .and_then(|recording| recording.progress().sticky_fault)
            .and_then(auto_stop_reason),
    ) else {
        return Ok(());
    };
    if let Some(recording) = runtime.active_recording_mut() {
        recording.mark_auto_stopped();
    }
    let stopped_at = Instant::now();
    eprintln!(
        "uptime_ms={} dictation_id={} state=FinalizingAudio event=automatic_safe_stop auto_stopped=true reason={}",
        monotonic_uptime_ms(),
        id.0,
        reason.label()
    );
    let notices = {
        let mut io = ProductionIo {
            overlay,
            tray,
            worker,
            microphone,
            context,
            capture,
            released_at: Some(stopped_at),
        };
        runtime.hold_ended_at(stopped_at, &mut io)?
    };
    report_notices(notices);
    Ok(())
}

fn poll_incremental_transcription(
    runtime: &AppRuntime<TargetSnapshot, ExtendedRecording>,
    planner: &mut IncrementalPlanner,
    worker: &TranscriptionWorker,
    language: &str,
    minimum_rms: f32,
) {
    if runtime.state() != RuntimeState::Listening {
        if let Some(id) = planner.active_id() {
            if matches!(
                runtime.state(),
                RuntimeState::Transcribing
                    | RuntimeState::Normalizing
                    | RuntimeState::Cleaning
                    | RuntimeState::ReadyToInsert
                    | RuntimeState::Inserting
            ) {
                planner.finish(id);
            } else {
                planner.cancel();
                let _ = worker.cancel_incremental(id);
                eprintln!(
                    "dictation_id={} state={:?} event=incremental_cancelled",
                    id.0,
                    runtime.state()
                );
            }
        }
        return;
    }

    let Some(id) = runtime.active_id() else {
        return;
    };
    if planner.active_id() != Some(id) {
        if let Some(stale) = planner.cancel() {
            let _ = worker.cancel_incremental(stale);
        }
        planner.start(id);
    }
    let Some(recording) = runtime.active_recording() else {
        planner.retry(id);
        let _ = worker.cancel_incremental(id);
        return;
    };
    let captured = recording.captured_duration();
    if !planner.needs_probe(id, captured) {
        return;
    }

    // This is a boundary hint, not endpoint trimming. The overlap is as long as
    // the entire probe, and the untouched full recording remains the fallback.
    let silence_threshold = minimum_rms.clamp(0.000_8, 0.003);
    let silence_observed = recording
        .recent_rms(SILENCE_PROBE_DURATION)
        .is_ok_and(|rms| rms <= silence_threshold);
    let Some(plan) = planner.observe(id, captured, silence_observed) else {
        return;
    };
    let range = match sample_range_for_duration(plan.range.start, plan.range.end) {
        Ok(range) => range,
        Err(error) => {
            planner.retry(id);
            eprintln!(
                "dictation_id={} state=Listening event=incremental_fallback reason=invalid_range error={error}",
                id.0
            );
            return;
        }
    };
    let clip = match recording.snapshot(range).and_then(audio_span_to_clip) {
        Ok(clip) => clip,
        Err(error) => {
            planner.retry(id);
            eprintln!(
                "dictation_id={} state=Listening event=incremental_fallback reason=snapshot_failed error={error}",
                id.0
            );
            return;
        }
    };
    let audio_duration = clip.duration();
    match worker.transcribe_partial(
        plan,
        clip,
        language.to_owned(),
        silence_threshold,
        recording.ownership_acknowledger(),
    ) {
        Ok(()) => eprintln!(
            "dictation_id={} state=Listening event=incremental_partial_submitted sequence={} boundary={:?} audio_ms={}",
            id.0,
            plan.sequence,
            plan.boundary,
            audio_duration.as_millis()
        ),
        Err(error) => {
            planner.retry(id);
            eprintln!(
                "dictation_id={} state=Listening event=incremental_fallback reason=submit_failed error={error}",
                id.0
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn recover_runtime_after_resume(
    runtime: &mut AppRuntime<TargetSnapshot, ExtendedRecording>,
    overlay: &StatusOverlay,
    tray: &SystemTray,
    worker: &TranscriptionWorker,
    incremental: &mut IncrementalPlanner,
    microphone: Option<&str>,
    context: &DictationContext,
    capture: &ExtendedCaptureFactory,
) -> Result<()> {
    let runtime_id = runtime.active_id();
    let planner_id = incremental.cancel();
    if let Some(id) = runtime_id {
        let _ = worker.cancel_incremental(id);
    }
    if let Some(id) = planner_id.filter(|id| Some(*id) != runtime_id) {
        let _ = worker.cancel_incremental(id);
    }
    let mut io = ProductionIo {
        overlay,
        tray,
        worker,
        microphone,
        context,
        capture,
        released_at: None,
    };
    let notices = runtime
        .recover_after_system_resume(&mut io)
        .context("failed to recover dictation after system resume")?;
    report_notices(notices);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_test_dictation(
    runtime: &mut AppRuntime<TargetSnapshot, ExtendedRecording>,
    overlay: &StatusOverlay,
    tray: &SystemTray,
    worker: &TranscriptionWorker,
    microphone: Option<&str>,
    context: &mut DictationContext,
    settings: &Settings,
    persistence: &Persistence,
    capture: &ExtendedCaptureFactory,
    workloads: &Arc<WorkloadCoordinator>,
    active_dictation_activity: &mut Option<RuntimeActivityLease>,
) -> Result<()> {
    if runtime.state() == RuntimeState::Idle {
        if active_dictation_activity.is_none() {
            *active_dictation_activity = Some(
                workloads
                    .try_begin(RuntimeActivityKind::Dictation)
                    .map_err(|error| anyhow!(error))?,
            );
        }
        *context = DictationContext::global(settings, context.verified_variant)?;
        context.resolve_prompts(persistence);
        runtime.configure_next_dictation(
            context.language.clone(),
            context.runtime_formatting,
            settings.recognition.minimum_rms,
        )?;
    }
    let released_at = (runtime.state() == RuntimeState::Listening).then(Instant::now);
    if let (Some(released_at), Some(id)) = (released_at, runtime.active_id()) {
        log_release_received(id, released_at, "test_dictation_button");
    }
    let mut io = ProductionIo {
        overlay,
        tray,
        worker,
        microphone,
        context,
        capture,
        released_at: None,
    };
    let notices = match runtime.state() {
        RuntimeState::Idle => runtime.hold_started(None, &mut io)?,
        RuntimeState::Listening => runtime.hold_ended_at(
            released_at.expect("listening test dictation has a release timestamp"),
            &mut io,
        )?,
        _ => Vec::new(),
    };
    report_notices(notices);
    if runtime.is_clean_idle() {
        active_dictation_activity.take();
    }
    Ok(())
}

fn report_notices(notices: Vec<RuntimeNotice<ClipboardOnlyReason>>) {
    for notice in notices {
        match notice {
            RuntimeNotice::BusyRejected { id, state } => {
                log_state(id, state, "activation_rejected_busy");
            }
            RuntimeNotice::RecordingStarted { id } => {
                println!("Listening...");
                log_state(Some(id), RuntimeState::Listening, "recording_started");
            }
            RuntimeNotice::RecordingStopped {
                id,
                audio_finalization_time,
            } => {
                eprintln!(
                    "uptime_ms={} dictation_id={} state=FinalizingAudio event=audio_finalized release_to_audio_finalized_ms={}",
                    monotonic_uptime_ms(),
                    id.0,
                    audio_finalization_time.as_millis()
                );
            }
            RuntimeNotice::AudioBackendWarning { id, state, count } => {
                eprintln!(
                    "dictation_id={} state={state:?} event=audio_backend_warning warning_count={count}",
                    id.0
                );
            }
            RuntimeNotice::NoSpeech { id, event } => {
                log_state(Some(id), RuntimeState::Cancelled, event);
                if event == "silence_rejected" {
                    println!("No clear speech detected.");
                }
            }
            RuntimeNotice::TranscriptionStarted { id } => {
                log_state(
                    Some(id),
                    RuntimeState::Transcribing,
                    "transcription_started",
                );
            }
            RuntimeNotice::CleanupStarted { id } => {
                log_state(Some(id), RuntimeState::Cleaning, "cleanup_started");
            }
            RuntimeNotice::RecoveredAfterResume { cancelled_id } => {
                log_state(
                    cancelled_id,
                    RuntimeState::Idle,
                    "recovered_after_system_resume",
                );
            }
            RuntimeNotice::StaleTranscription { id, state } => {
                log_state(Some(id), state, "stale_transcription_discarded");
            }
            RuntimeNotice::Inserted { id, inference_time } => {
                println!(
                    "Inserted in {:.0} ms.",
                    inference_time.as_secs_f64() * 1_000.0
                );
                log_state(Some(id), RuntimeState::Inserting, "paste_injected");
            }
            RuntimeNotice::ClipboardReady { id, reason } => {
                println!("Ready to paste from the clipboard ({reason:?}).");
                log_state(Some(id), RuntimeState::Inserting, "clipboard_only");
            }
            RuntimeNotice::Failure { id, event, message } => {
                log_state(id, RuntimeState::Faulted, event);
                match event {
                    "audio_start_failed" => {
                        eprintln!("Could not start the microphone: {message}");
                    }
                    "audio_finish_failed" => {
                        eprintln!("Could not finish the recording: {message}");
                    }
                    "transcription_failed" => eprintln!("Transcription failed: {message}"),
                    "transcription_submit_failed" => {
                        eprintln!("Could not submit the transcription: {message}");
                    }
                    "insertion_failed" => {
                        eprintln!("Could not prepare the transcript for insertion: {message}");
                    }
                    _ => eprintln!("Phorminx runtime failure: {message}"),
                }
            }
            RuntimeNotice::StatusUpdateFailed { message } => {
                eprintln!(
                    "dictation_id=0 state=Overlay event=status_update_failed error={message}"
                );
            }
        }
    }
}

fn log_state(id: Option<DictationId>, state: RuntimeState, event: &'static str) {
    let id = id.map_or(0, |id| id.0);
    eprintln!(
        "uptime_ms={} dictation_id={id} state={state:?} event={event}",
        monotonic_uptime_ms()
    );
}

fn log_release_received(id: DictationId, released_at: Instant, source: &'static str) {
    eprintln!(
        "dictation_id={} event=recording_stop_requested source={source}",
        id.0
    );
    let _ = released_at;
    eprintln!(
        "uptime_ms={} dictation_id={} state=FinalizingAudio event=release_received release_to_event_ms=0",
        monotonic_uptime_ms(),
        id.0
    );
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum TerminalOutcome {
    Inserted,
    ClipboardReady,
    EmptyTranscript,
    InsertionFailed,
    Stale,
    OtherFailure,
}

impl TerminalOutcome {
    fn is_success(self) -> bool {
        matches!(self, Self::Inserted | Self::ClipboardReady)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Inserted => "inserted",
            Self::ClipboardReady => "clipboard_ready",
            Self::EmptyTranscript => "empty_transcript",
            Self::InsertionFailed => "insertion_failed",
            Self::Stale => "stale",
            Self::OtherFailure => "other_failure",
        }
    }
}

fn terminal_outcome<R>(notices: &[RuntimeNotice<R>]) -> TerminalOutcome {
    if notices
        .iter()
        .any(|notice| matches!(notice, RuntimeNotice::Inserted { .. }))
    {
        return TerminalOutcome::Inserted;
    }
    if notices
        .iter()
        .any(|notice| matches!(notice, RuntimeNotice::ClipboardReady { .. }))
    {
        return TerminalOutcome::ClipboardReady;
    }
    if notices
        .iter()
        .any(|notice| matches!(notice, RuntimeNotice::NoSpeech { .. }))
    {
        return TerminalOutcome::EmptyTranscript;
    }
    if notices.iter().any(|notice| {
        matches!(
            notice,
            RuntimeNotice::Failure {
                event: "insertion_failed",
                ..
            }
        )
    }) {
        return TerminalOutcome::InsertionFailed;
    }
    if notices
        .iter()
        .any(|notice| matches!(notice, RuntimeNotice::StaleTranscription { .. }))
    {
        return TerminalOutcome::Stale;
    }
    TerminalOutcome::OtherFailure
}

fn record_terminal_failure(id: DictationId, outcome: TerminalOutcome) {
    static EMPTY_TRANSCRIPTS: AtomicU64 = AtomicU64::new(0);
    static INSERTION_FAILURES: AtomicU64 = AtomicU64::new(0);
    static STALE_RESULTS: AtomicU64 = AtomicU64::new(0);
    static OTHER_FAILURES: AtomicU64 = AtomicU64::new(0);
    let counter = match outcome {
        TerminalOutcome::EmptyTranscript => &EMPTY_TRANSCRIPTS,
        TerminalOutcome::InsertionFailed => &INSERTION_FAILURES,
        TerminalOutcome::Stale => &STALE_RESULTS,
        TerminalOutcome::Inserted
        | TerminalOutcome::ClipboardReady
        | TerminalOutcome::OtherFailure => &OTHER_FAILURES,
    };
    let count = counter.fetch_add(1, Ordering::Relaxed) + 1;
    eprintln!(
        "uptime_ms={} dictation_id={} state=Idle event=release_terminal_failed category={} failure_count={count}",
        monotonic_uptime_ms(),
        id.0,
        outcome.label()
    );
}

fn monotonic_uptime_ms() -> u128 {
    static STARTED: OnceLock<Instant> = OnceLock::new();
    STARTED.get_or_init(Instant::now).elapsed().as_millis()
}

fn whisper_backend_preference(value: AccurateBackendPreference) -> WhisperBackendPreference {
    match value {
        AccurateBackendPreference::Auto => WhisperBackendPreference::Auto,
        AccurateBackendPreference::Vulkan => WhisperBackendPreference::Vulkan,
        AccurateBackendPreference::Cpu => WhisperBackendPreference::Cpu,
    }
}

struct TranscriptionWorker {
    recovery: phorminx_app::text_recovery::RecoveryJournal,
    recovery_policy: Persistence,
    commands: Sender<WorkerCommand>,
    instant_audio: mpsc::SyncSender<InstantAudioCommand>,
    results: Receiver<WorkerEvent>,
    cancellations: Arc<CancellationRegistry>,
    shutting_down: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    readiness: Option<WhisperReadiness>,
}

#[derive(Default)]
struct InstantPump {
    active_id: Option<DictationId>,
    /// The worker accepted this dictation's recognizer request.
    begun: bool,
    degraded: bool,
    submitted_through: u64,
    /// A batch the worker had no room for yet. The capture keeps every sample
    /// until the recognizer commits it, so a busy worker only delays the live
    /// stream; it is retried on the next tick, in order, before new audio.
    pending: Option<InstantBatch>,
}

/// One contiguous span of live audio for the Instant recognizer.
#[derive(Debug, PartialEq)]
struct InstantBatch {
    samples: Vec<f32>,
    sample_rate: u32,
    dropped_samples: u64,
}

/// What happened when the pump handed something to the worker.
#[derive(Debug, PartialEq)]
enum InstantSend<T> {
    Sent,
    /// The worker's queue was full (it can stall for a few hundred ms while
    /// Vosk finalizes an endpoint); the value comes back for a retry.
    Busy(T),
    Unavailable,
}

impl InstantPump {
    fn reset_for(&mut self, id: DictationId) -> Option<DictationId> {
        self.begun = false;
        self.degraded = false;
        self.submitted_through = 0;
        self.pending = None;
        self.active_id.replace(id)
    }

    /// Submits `batch` at the current stream position. Returns false when the
    /// stream should stop for this tick (worker busy) or for good (degraded).
    fn submit(
        &mut self,
        batch: InstantBatch,
        send: impl FnOnce(u64, InstantBatch) -> InstantSend<InstantBatch>,
    ) -> bool {
        let count = batch.samples.len() as u64;
        match send(self.submitted_through, batch) {
            InstantSend::Sent => {
                self.submitted_through = self.submitted_through.saturating_add(count);
                true
            }
            InstantSend::Busy(batch) => {
                self.pending = Some(batch);
                false
            }
            InstantSend::Unavailable => {
                self.degraded = true;
                false
            }
        }
    }
}

fn poll_instant_transcription(
    runtime: &mut AppRuntime<TargetSnapshot, ExtendedRecording>,
    pump: &mut InstantPump,
    worker: &TranscriptionWorker,
) {
    if runtime.state() != RuntimeState::Listening {
        if let Some(id) = pump.active_id.take()
            && !matches!(
                runtime.state(),
                RuntimeState::Transcribing
                    | RuntimeState::Normalizing
                    | RuntimeState::Cleaning
                    | RuntimeState::ReadyToInsert
                    | RuntimeState::Inserting
            )
        {
            let _ = worker.cancel_incremental(id);
        }
        return;
    }
    let Some(id) = runtime.active_id() else {
        return;
    };
    let Some(recording) = runtime.active_recording_mut() else {
        return;
    };
    if pump.active_id != Some(id)
        && let Some(stale) = pump.reset_for(id)
    {
        let _ = worker.cancel_incremental(stale);
    }
    if !pump.begun && !pump.degraded {
        match worker.instant_begin(
            id,
            recording.sample_rate(),
            recording.ownership_acknowledger(),
        ) {
            InstantSend::Sent => pump.begun = true,
            // Retried next tick; nothing is drained until the session exists.
            InstantSend::Busy(()) => return,
            InstantSend::Unavailable => pump.degraded = true,
        }
    }
    if pump.degraded {
        return;
    }
    if let Some(batch) = pump.pending.take()
        && !pump.submit(batch, |start, batch| worker.instant_audio(id, start, batch))
    {
        if pump.degraded {
            worker.degrade_instant(id);
        }
        return;
    }
    match recording.drain_streaming(16_384) {
        Ok(batch) => {
            if !batch.samples.is_empty()
                && !pump.submit(
                    InstantBatch {
                        samples: batch.samples,
                        sample_rate: batch.sample_rate,
                        dropped_samples: batch.dropped_samples,
                    },
                    |start, batch| worker.instant_audio(id, start, batch),
                )
                && pump.degraded
            {
                worker.degrade_instant(id);
            }
        }
        Err(error) => {
            if !pump.degraded {
                pump.degraded = true;
                worker.degrade_instant(id);
                eprintln!(
                    "dictation_id={} state=Listening event=instant_stream_degraded error={error}",
                    id.0
                );
            }
        }
    }
}

enum RecognizerConfig {
    Accurate {
        model: PathBuf,
        backend: WhisperBackendPreference,
    },
    Instant {
        runtime_bundle: PathBuf,
        model: PathBuf,
        language: String,
        minimum_rms: f32,
    },
}

enum LoadedRecognizer {
    Accurate(WhisperRecognizer),
    Instant { model: VoskModel, minimum_rms: f32 },
}

struct InstantSession {
    recognizer: VoskSession,
    sample_rate: u32,
    /// Absolute canonical sample accepted by the streaming decoder.
    accepted_through: u64,
    /// Absolute sample corresponding to local sample zero in `recognizer`.
    decoder_origin: u64,
    inference_time: Duration,
    degraded: bool,
    continuity_prefix: Vec<f32>,
    checkpoint_count: u64,
    ownership: InstantTranscriptOwnership,
    /// Audio not yet transferred to `ownership`, retained so a replacement
    /// decoder can re-read the lexical boundary at a forced rollover.
    uncommitted_audio: Vec<f32>,
    ownership_acknowledger: Option<OwnershipAcknowledger>,
    /// Last live text sent to the overlay and when, to send only changes at
    /// a bounded rate.
    preview: InstantPreview,
}

#[derive(Default)]
struct InstantPreview {
    text: String,
    checked_at: Option<Instant>,
}

const INSTANT_PREVIEW_INTERVAL: Duration = Duration::from_millis(150);
/// Live audio batches queued for the Instant worker. At the pump's ~25 ms
/// cadence this is well over a second of stall before the pump has to wait.
const INSTANT_AUDIO_QUEUE: usize = 64;
const INSTANT_DRAIN_GAP_WARNING: Duration = Duration::from_millis(150);
/// Single Vosk calls slower than this are logged: the live audio channel holds
/// only a few hundred milliseconds while the worker is busy.
const SLOW_INSTANT_STEP: Duration = Duration::from_millis(100);

/// Committed words followed by the decoder's current partial hypothesis.
fn instant_preview_text(committed: &str, partial: &str) -> String {
    match (committed.trim(), partial.trim()) {
        ("", partial) => partial.to_owned(),
        (committed, "") => committed.to_owned(),
        (committed, partial) => format!("{committed} {partial}"),
    }
}

fn send_instant_preview(
    session: &mut InstantSession,
    id: DictationId,
    results: &Sender<WorkerEvent>,
) {
    if session.degraded
        || session
            .preview
            .checked_at
            .is_some_and(|checked| checked.elapsed() < INSTANT_PREVIEW_INTERVAL)
    {
        return;
    }
    // Throttle every partial-result call, not only the ones that change the
    // text: in silence nothing changes, and each call costs decoder time.
    session.preview.checked_at = Some(Instant::now());
    let started = Instant::now();
    let partial = session.recognizer.partial_text().unwrap_or_default();
    if started.elapsed() > SLOW_INSTANT_STEP {
        eprintln!(
            "dictation_id={} state=Listening event=instant_partial_slow ms={}",
            id.0,
            started.elapsed().as_millis()
        );
    }
    let text = instant_preview_text(&session.ownership.text, &partial);
    if text.is_empty() || text == session.preview.text {
        return;
    }
    session.preview.text = text.clone();
    let _ = results.send(WorkerEvent::LivePreview { id, text });
}

#[derive(Default)]
struct InstantTranscriptOwnership {
    text: String,
    committed_through: u64,
}

impl InstantTranscriptOwnership {
    fn commit(&mut self, through: u64, text: &str) -> Result<bool, &'static str> {
        if through < self.committed_through {
            return Err("stale instant transcript frontier");
        }
        if through == self.committed_through {
            return Ok(false);
        }
        append_owned_text(&mut self.text, text);
        self.committed_through = through;
        Ok(true)
    }
}

fn append_owned_text(destination: &mut String, text: &str) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    if !destination.is_empty() {
        destination.push(' ');
    }
    destination.push_str(text);
}

#[cfg(test)]
mod spoken_rollover_tests;

#[cfg(test)]
mod accurate_stream_tests;

#[cfg(test)]
mod accurate_ownership_tests;

const INSTANT_ROLLOVER_TARGET_SAMPLES: u64 = WHISPER_SAMPLE_RATE as u64 * 30;
const INSTANT_ROLLOVER_OVERLAP_SAMPLES: u64 = WHISPER_SAMPLE_RATE as u64 * 2;
const VOSK_FEED_BATCH_SAMPLES: usize = 4_096;

enum InstantAudioCommand {
    Begin {
        id: DictationId,
        sample_rate: u32,
        ownership_acknowledger: OwnershipAcknowledger,
    },
    Audio {
        id: DictationId,
        start_sample: u64,
        samples: Vec<f32>,
        sample_rate: u32,
        dropped_samples: u64,
    },
    Cancel {
        id: DictationId,
    },
}

impl TranscriptionWorker {
    fn start(
        recognizer: RecognizerConfig,
        formatting: WorkerFormatting,
        aliases: Vec<LexiconEntry>,
        database_path: std::path::PathBuf,
    ) -> Result<Self> {
        let recovery_policy =
            Persistence::open_with_busy_timeout(&database_path, Duration::from_millis(50))?;
        let recovery = phorminx_app::text_recovery::RecoveryJournal::start(database_path)?;
        let worker_recovery = recovery.clone();
        let (command_tx, command_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        // Vosk can spend a few hundred milliseconds finalizing an endpoint in
        // silence; the queue absorbs that, and the pump retries when full.
        let (instant_audio_tx, instant_audio_rx) = mpsc::sync_channel(INSTANT_AUDIO_QUEUE);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let cancellations = Arc::new(CancellationRegistry::default());
        let worker_cancellations = Arc::clone(&cancellations);
        let worker_shutting_down = Arc::new(AtomicBool::new(false));
        let thread_shutting_down = Arc::clone(&worker_shutting_down);
        let thread = thread::Builder::new()
            .name("phorminx-transcription".to_owned())
            .spawn(move || {
                let recognizer = match recognizer {
                    RecognizerConfig::Accurate { model, backend } => {
                        WhisperRecognizer::load_with_backend(&model, backend)
                            .map(LoadedRecognizer::Accurate)
                            .map_err(|error| error.to_string())
                    }
                    RecognizerConfig::Instant {
                        runtime_bundle,
                        model,
                        language,
                        minimum_rms,
                    } => load_and_probe_resident(
                        || VoskModel::load(&runtime_bundle, &model, &language),
                        |model| {
                            // Loading the model alone does not prove that the native runtime can
                            // construct a recognizer. Probe that boundary before advertising Ready.
                            let probe = model.session(16_000)?;
                            drop(probe);
                            Ok(())
                        },
                    )
                        .map(|model| LoadedRecognizer::Instant { model, minimum_rms })
                        .map_err(|error| error.to_string()),
                };
                let recognizer = match recognizer {
                    Ok(recognizer) => recognizer,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error.to_string()));
                        return;
                    }
                };
                let readiness = match &recognizer {
                    LoadedRecognizer::Accurate(recognizer) => {
                        let readiness = recognizer.readiness();
                        eprintln!(
                            "dictation_id=0 state=Starting event=stt_backend_ready requested_backend={} active_backend={} fallback={} device_present={} model_load_ms={}",
                            readiness.requested.as_str(),
                            readiness.backend.as_str(),
                            readiness.fallback_from.is_some(),
                            readiness.device_name.is_some(),
                            readiness.model_load_time.as_millis()
                        );
                        Some(readiness)
                    }
                    LoadedRecognizer::Instant { model, .. } => {
                        eprintln!(
                            "dictation_id=0 state=Starting event=stt_backend_ready backend=vosk device_present=false model_load_ms={}",
                            model.load_time().as_millis()
                        );
                        None
                    }
                };
                let mut formatting = formatting;
                let mut ollama = formatting.model.as_ref().map(|_| formatting_ollama_client());
                let ollama_activity = if formatting.uses_ollama() {
                    production_workload_coordinator()
                        .try_begin(RuntimeActivityKind::OllamaModelPin)
                        .ok()
                } else {
                    None
                };
                if formatting.uses_ollama() {
                    let identity_started = Instant::now();
                    // Starting a verified local daemon does not authorize a
                    // model. The exact saved identity is checked immediately
                    // below before any transcript can be sent.
                    phorminx_app::ollama_recovery::recover_local_ollama(&thread_shutting_down);
                    let verified = match (
                        ollama.as_ref(),
                        formatting.model.as_ref(),
                        formatting.model_identity.as_ref(),
                        ollama_activity.as_ref(),
                    ) {
                        (Some(_), Some(model), Some(identity), Some(_activity)) => {
                            installed_ollama_identity_matches(
                                &production_ollama_client(),
                                model,
                                identity,
                                &CancellationToken::new(),
                            )
                        }
                        _ => false,
                    };
                    if !verified {
                        ollama = None;
                        eprintln!(
                            "dictation_id=0 state=Starting event=ollama_identity_unverified recovery=deterministic"
                        );
                    }
                    eprintln!(
                        "dictation_id=0 state=Starting event=ollama_identity_checked verified={verified} ms={}",
                        identity_started.elapsed().as_millis()
                    );
                }
                if ready_tx.send(Ok(readiness)).is_err() {
                    return;
                }

                // Keep the app-owned Ollama workload lease for the worker's
                // lifetime. Setup pulls cannot replace the selected tag while
                // this verified resident formatting session is active. An
                // external Ollama client can still mutate the tag; a restart
                // re-runs the identity probe before formatting is enabled.
                // A live formatting change replaces the lease and re-probes.
                let mut ollama_lease = ollama_activity;
                let mut aliases = aliases;
                if let LoadedRecognizer::Accurate(recognizer) = &recognizer {
                    recognizer.set_vocabulary_hint(lexicon_vocabulary_hint(&aliases));
                }
                let mut incremental_sessions: HashMap<DictationId, PartialAccumulator> = HashMap::new();
                let mut instant_sessions: HashMap<DictationId, InstantSession> = HashMap::new();
                let mut checkpoint_clock = phorminx_app::text_recovery::CheckpointClock::default();
                // Each probe is tagged with the formatting generation it
                // verified, so a result for a replaced model is discarded.
                let mut recovery_probe: Option<(u64, Receiver<bool>)> = None;
                let mut formatting_generation = 0_u64;
                let mut last_instant_drain = Instant::now();
                let mut last_recovery_attempt: Option<Instant> = None;
                if formatting.uses_ollama()
                    && let (Some(client), Some(model)) = (&ollama, &formatting.model)
                {
                    let client = client.clone();
                    let model = model.clone();
                    let keep_alive = formatting.keep_alive.clone();
                    let _ = thread::Builder::new()
                        .name("phorminx-ollama-warmup".to_owned())
                        .spawn(move || {
                            let Ok(_compute) = production_workload_coordinator()
                                .try_begin(RuntimeActivityKind::Ollama)
                            else {
                                return;
                            };
                            let cancel = CancellationToken::new();
                            let event = match client.warm_up(&model, keep_alive, &cancel) {
                                Ok(()) => "ollama_warmup_ready",
                                Err(error) => {
                                    eprintln!(
                                        "dictation_id=0 state=Starting event=ollama_warmup_degraded error={error}"
                                    );
                                    return;
                                }
                            };
                            eprintln!("dictation_id=0 state=Starting event={event}");
                        });
                }

                loop {
                    // A daemon missing at launch or stopped later must not
                    // disable AI formatting until Phorminx restarts. Recovery
                    // runs off-thread so it cannot stall live audio draining.
                    if let Some((generation, probe)) = recovery_probe.as_ref() {
                        match probe.try_recv() {
                            Ok(verified) => {
                                if verified && *generation == formatting_generation {
                                    ollama = Some(formatting_ollama_client());
                                    eprintln!("dictation_id=0 event=ollama_recovery_ready");
                                }
                                recovery_probe = None;
                            }
                            Err(TryRecvError::Disconnected) => recovery_probe = None,
                            Err(TryRecvError::Empty) => {}
                        }
                    }
                    if ollama.is_none() && formatting.uses_ollama()
                        && ollama_lease.is_some() && recovery_probe.is_none()
                        && last_recovery_attempt.is_none_or(|last| last.elapsed() >= Duration::from_secs(30))
                        && let (Some(model), Some(identity)) = (formatting.model.clone(), formatting.model_identity.clone())
                    {
                        last_recovery_attempt = Some(Instant::now());
                        let (tx, rx) = mpsc::channel();
                        let shutdown = Arc::clone(&thread_shutting_down);
                        if thread::Builder::new().name("phorminx-ollama-recovery".into()).spawn(move || {
                            let available = phorminx_app::ollama_recovery::recover_local_ollama(&shutdown);
                            let verified = available && !shutdown.load(Ordering::Acquire)
                                && installed_ollama_identity_matches(&production_ollama_client(), &model, &identity, &CancellationToken::new());
                            let _ = tx.send(verified);
                        }).is_ok() {
                            recovery_probe = Some((formatting_generation, rx));
                        }
                    }
                    let drain_gap = last_instant_drain.elapsed();
                    if drain_gap > INSTANT_DRAIN_GAP_WARNING && !instant_sessions.is_empty() {
                        eprintln!(
                            "dictation_id=0 state=Listening event=instant_drain_gap ms={}",
                            drain_gap.as_millis()
                        );
                    }
                    drain_instant_audio(
                        &recognizer,
                        &instant_audio_rx,
                        &mut instant_sessions,
                        &result_tx,
                    );
                    last_instant_drain = Instant::now();
                    for (id, session) in &instant_sessions {
                        worker_recovery.checkpoint(&mut checkpoint_clock, id.0, &session.ownership.text, false);
                    }
                    let command = match command_rx.recv_timeout(Duration::from_millis(10)) {
                        Ok(command) => command,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    };
                    if thread_shutting_down.load(Ordering::Acquire) {
                        match command {
                            WorkerCommand::Shutdown => break,
                            WorkerCommand::CancelIncremental { id } => {
                                incremental_sessions.remove(&id);
                                worker_cancellations.acknowledge(id);
                            }
                            _ => {}
                        }
                        continue;
                    }
                    match command {
                        WorkerCommand::TranscribePartial {
                            plan,
                            clip,
                            language,
                            silence_threshold,
                            ownership_acknowledger,
                        } => {
                            if worker_job_cancelled(
                                &worker_cancellations,
                                &thread_shutting_down,
                                plan.id,
                            ) {
                                incremental_sessions.remove(&plan.id);
                                if result_tx
                                    .send(WorkerEvent::PartialCompleted {
                                        id: plan.id,
                                        sequence: plan.sequence,
                                        succeeded: false,
                                        committed_through: None,
                                        repair_from: None,
                                        recognized_speech: false,
                                        compute_time: Duration::ZERO,
                                        audio_duration: clip.duration(),
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                                continue;
                            }
                            let LoadedRecognizer::Accurate(recognizer) = &recognizer else {
                                continue;
                            };
                            let partial_id = plan.id;
                            let partial_abort = worker_cancellations.begin_partial(partial_id);
                            let event = process_partial_transcription(
                                recognizer,
                                &mut incremental_sessions,
                                plan,
                                clip,
                                &language,
                                silence_threshold,
                                &partial_abort,
                            );
                            worker_cancellations.end_partial(partial_id);
                            if let Some(session) = incremental_sessions.get(&partial_id) {
                                worker_recovery.checkpoint(&mut checkpoint_clock, partial_id.0, &session.text, false);
                                if !session.text.trim().is_empty() {
                                    let _ = result_tx.send(WorkerEvent::LivePreview {
                                        id: partial_id,
                                        text: session.text.clone(),
                                    });
                                }
                            }
                            if let WorkerEvent::PartialCompleted {
                                committed_through: Some(frontier),
                                ..
                            } = &event
                            {
                                ownership_acknowledger.acknowledge(
                                    frontier.saturating_sub(ACCURATE_REPAIR_OVERLAP_SAMPLES),
                                );
                            }
                            if result_tx.send(event).is_err() {
                                break;
                            }
                        }
                        WorkerCommand::Transcribe {
                            id,
                            released_at,
                            audio,
                            language,
                            audio_context,
                            formatting: dictation_formatting,
                            app_executable,
                            timing,
                        } => {
                            // Clear the release-priority tombstone only when
                            // the final command reaches the head of the FIFO.
                            // Every older queued partial therefore observes an
                            // already-aborted flag in `begin_partial`.
                            worker_cancellations.begin_final(id);
                            let worker_started_at = Instant::now();
                            if worker_job_cancelled(
                                &worker_cancellations,
                                &thread_shutting_down,
                                id,
                            ) {
                                incremental_sessions.remove(&id);
                                continue;
                            }
                            let pre_stt_time = elapsed_since_release(released_at, Instant::now());
                            drain_instant_audio(
                                &recognizer,
                                &instant_audio_rx,
                                &mut instant_sessions,
                                &result_tx,
                            );
                            let stats = audio.stats();
                            let incremental = incremental_sessions.remove(&id);
                            let instant = instant_sessions.remove(&id);
                            let checkpoint_count = match &recognizer {
                                LoadedRecognizer::Accurate(_) => incremental
                                    .as_ref()
                                    .map_or(0, |session| u64::from(session.next_sequence)),
                                LoadedRecognizer::Instant { .. } => instant
                                    .as_ref()
                                    .map_or(0, |session| session.checkpoint_count),
                            };
                            let repair_count = match (&recognizer, &instant) {
                                (LoadedRecognizer::Instant { .. }, Some(session)) if session.degraded => 1,
                                (LoadedRecognizer::Accurate(_), _)
                                    if incremental
                                        .as_ref()
                                        .is_none_or(|session| session.degraded.is_some()) =>
                                {
                                    1
                                }
                                _ => 0,
                            };
                            let recognition = (*audio).resolve().and_then(|mut audio| {
                                let recognition = match (&recognizer, &mut audio) {
                                    (LoadedRecognizer::Accurate(recognizer), FinalAudioSource::Short { clip, .. }) => transcribe_final(
                                        recognizer, incremental, clip, &language, audio_context, id,
                                    ),
                                    (LoadedRecognizer::Accurate(recognizer), FinalAudioSource::Extended { audio, stats }) => transcribe_extended_accurate(
                                        recognizer, incremental, audio, *stats, &language, id,
                                    ),
                                    (LoadedRecognizer::Instant { model, minimum_rms }, FinalAudioSource::Short { clip, .. }) => transcribe_instant_final(
                                        model, instant, clip, id, *minimum_rms,
                                    ).map_err(|error| error.to_string()),
                                    (LoadedRecognizer::Instant { model, minimum_rms }, FinalAudioSource::Extended { audio, stats }) => transcribe_extended_instant(
                                        model, instant, audio, *stats, id, *minimum_rms,
                                    ).map_err(|error| error.to_string()),
                                    (_, FinalAudioSource::Pending { .. }) => Err("final audio did not resolve".to_owned()),
                                };
                                let cleanup = audio.cleanup();
                                require_audio_cleanup(recognition, cleanup)
                            });
                            let result = match recognition {
                                Ok(transcript) => {
                                    worker_recovery.checkpoint(&mut checkpoint_clock, id.0, &transcript.text, true);
                                    // Whisper cannot be preempted safely today,
                                    // so cancellation is checked again before
                                    // any cleanup event or potentially long
                                    // Ollama pass begins.
                                    if worker_job_cancelled(
                                        &worker_cancellations,
                                        &thread_shutting_down,
                                        id,
                                    ) {
                                        incremental_sessions.remove(&id);
                                        continue;
                                    }
                                    if dictation_formatting.uses_ollama()
                                        && result_tx
                                            .send(WorkerEvent::CleanupStarted { id })
                                            .is_err()
                                    {
                                        break;
                                    }
                                    if worker_job_cancelled(
                                        &worker_cancellations,
                                        &thread_shutting_down,
                                        id,
                                    ) {
                                        incremental_sessions.remove(&id);
                                        continue;
                                    }
                                    let formatting_cancel =
                                        worker_cancellations.begin_formatting(id);
                                    if worker_job_cancelled(
                                        &worker_cancellations,
                                        &thread_shutting_down,
                                        id,
                                    ) {
                                        formatting_cancel.cancel();
                                        worker_cancellations.end_formatting(id);
                                        incremental_sessions.remove(&id);
                                        continue;
                                    }
                                    let mut processed = process_transcript(
                                        transcript,
                                        &language,
                                        &dictation_formatting,
                                        ollama.as_ref(),
                                        &aliases,
                                        app_executable.as_deref(),
                                        &formatting_cancel,
                                    );
                                    if processed.warnings.iter().any(|warning|
                                        warning == "ollama_fallback:service_unavailable"
                                            || warning == "ollama_document:service_lost")
                                    {
                                        // Keep the deterministic output of this
                                        // dictation; a fresh pin is mandatory
                                        // before a recovered daemon is reused.
                                        ollama = None;
                                        last_recovery_attempt = None;
                                    }
                                    processed.terminal.checkpoint_count = Some(checkpoint_count);
                                    processed.terminal.checkpoint_repair_count = Some(repair_count);
                                    processed.terminal.peak_retained_audio_ms = Some(
                                        stats.peak_retained_samples.saturating_mul(1_000) / 16_000,
                                    );
                                    processed.terminal.auto_stopped = Some(stats.auto_stopped);
                                    processed.pre_stt_time = pre_stt_time;
                                    eprintln!(
                                        "dictation_id={} state=Cleaning event=release_pipeline_stages pre_stt_ms={} stt_compute_ms={} formatting_ms={}",
                                        id.0,
                                        processed.pre_stt_time.as_millis(),
                                        processed.transcript.inference_time.as_millis(),
                                        processed.formatting_time.as_millis()
                                    );
                                    processed.lifecycle = Some(LifecycleTiming {
                                        release: timing,
                                        worker_started_at,
                                        worker_completed_at: Instant::now(),
                                    });
                                    worker_cancellations.end_formatting(id);
                                    if worker_job_cancelled(
                                        &worker_cancellations,
                                        &thread_shutting_down,
                                        id,
                                    ) {
                                        incremental_sessions.remove(&id);
                                        continue;
                                    }
                                    Ok(processed)
                                }
                                Err(error) => Err(error.to_string()),
                            };
                            if result.is_err() { worker_recovery.interrupted(id.0); }
                            if result_tx
                                .send(WorkerEvent::Completed(Box::new(WorkerResult {
                                    id,
                                    result,
                                })))
                                .is_err()
                            {
                                break;
                            }
                        }
                        WorkerCommand::CancelIncremental { id } => {
                            incremental_sessions.remove(&id);
                            instant_sessions.remove(&id);
                            worker_cancellations.acknowledge(id);
                        }
                        WorkerCommand::DegradeInstant { id } => {
                            if let Some(session) = instant_sessions.get_mut(&id) {
                                mark_instant_degraded(
                                    session,
                                    id,
                                    "transport_backpressure",
                                    &result_tx,
                                );
                            } else {
                                if let LoadedRecognizer::Instant { model, .. } = &recognizer
                                    && let Ok(recognizer) = model.session(16_000)
                                {
                                    instant_sessions.insert(
                                        id,
                                        InstantSession {
                                            recognizer,
                                            sample_rate: 16_000,
                                            accepted_through: 0,
                                            decoder_origin: 0,
                                            inference_time: Duration::ZERO,
                                            degraded: true,
                                            continuity_prefix: Vec::new(),
                                            checkpoint_count: 0,
                                            ownership: InstantTranscriptOwnership::default(),
                                            uncommitted_audio: Vec::new(),
                                            ownership_acknowledger: None,
                                            preview: InstantPreview::default(),
                                        },
                                    );
                                }
                                let _ = result_tx.send(WorkerEvent::InstantDegraded {
                                    id,
                                    reason: "transport_backpressure",
                                });
                            }
                        }
                        WorkerCommand::ReloadAliases(updated) => {
                            if let LoadedRecognizer::Accurate(recognizer) = &recognizer {
                                recognizer.set_vocabulary_hint(lexicon_vocabulary_hint(&updated));
                            }
                            aliases = updated;
                        }
                        WorkerCommand::ReconfigureFormatting(updated) => {
                            // No model is trusted until the off-thread probe
                            // above re-verifies the exact saved identity.
                            // Dictations in that window keep deterministic text.
                            formatting_generation = formatting_generation.wrapping_add(1);
                            ollama = None;
                            recovery_probe = None;
                            last_recovery_attempt = None;
                            ollama_lease = None;
                            if updated.uses_ollama() {
                                ollama_lease = production_workload_coordinator()
                                    .try_begin(RuntimeActivityKind::OllamaModelPin)
                                    .ok();
                            }
                            eprintln!(
                                "dictation_id=0 state=Idle event=formatting_reconfigured uses_ollama={}",
                                updated.uses_ollama()
                            );
                            formatting = *updated;
                        }
                        WorkerCommand::Shutdown => break,
                    }
                }
            })?;

        match ready_rx.recv() {
            Ok(Ok(readiness)) => Ok(Self {
                recovery,
                recovery_policy,
                commands: command_tx,
                instant_audio: instant_audio_tx,
                results: result_rx,
                cancellations,
                shutting_down: worker_shutting_down,
                thread: Some(thread),
                readiness,
            }),
            Ok(Err(message)) => {
                let _ = thread.join();
                recovery.stop();
                Err(anyhow!(message))
            }
            Err(_) => {
                let _ = thread.join();
                recovery.stop();
                Err(anyhow!("transcription worker exited during startup"))
            }
        }
    }

    fn transcribe(&self, request: TranscriptionRequest) -> Result<()> {
        let TranscriptionRequest {
            id,
            released_at,
            audio,
            language,
            audio_context,
            formatting,
            app_executable,
            timing,
        } = request;
        // Publish release priority before the FIFO send. A running partial sees
        // this through whisper.cpp's abort callback and yields to the final.
        self.cancellations.prioritize_final(id);
        if self
            .commands
            .send(WorkerCommand::Transcribe {
                id,
                released_at,
                audio: Box::new(audio),
                language,
                audio_context,
                formatting,
                app_executable,
                timing,
            })
            .is_err()
        {
            self.cancellations.clear_final_priority(id);
            return Err(anyhow!("transcription worker is unavailable"));
        }
        Ok(())
    }

    fn readiness(&self) -> Option<&WhisperReadiness> {
        self.readiness.as_ref()
    }

    fn transcribe_partial(
        &self,
        plan: phorminx_app::incremental::ChunkPlan,
        clip: AudioClip,
        language: String,
        silence_threshold: f32,
        ownership_acknowledger: OwnershipAcknowledger,
    ) -> Result<()> {
        self.commands
            .send(WorkerCommand::TranscribePartial {
                plan,
                clip,
                language,
                silence_threshold,
                ownership_acknowledger,
            })
            .map_err(|_| anyhow!("transcription worker is unavailable"))
    }

    fn instant_begin(
        &self,
        id: DictationId,
        sample_rate: u32,
        ownership_acknowledger: OwnershipAcknowledger,
    ) -> InstantSend<()> {
        match self.instant_audio.try_send(InstantAudioCommand::Begin {
            id,
            sample_rate,
            ownership_acknowledger,
        }) {
            Ok(()) => InstantSend::Sent,
            Err(mpsc::TrySendError::Full(_)) => InstantSend::Busy(()),
            Err(mpsc::TrySendError::Disconnected(_)) => {
                let _ = self.commands.send(WorkerCommand::DegradeInstant { id });
                InstantSend::Unavailable
            }
        }
    }

    fn instant_audio(
        &self,
        id: DictationId,
        start_sample: u64,
        batch: InstantBatch,
    ) -> InstantSend<InstantBatch> {
        if batch.samples.is_empty() {
            return InstantSend::Sent;
        }
        match self.instant_audio.try_send(InstantAudioCommand::Audio {
            id,
            start_sample,
            samples: batch.samples,
            sample_rate: batch.sample_rate,
            dropped_samples: batch.dropped_samples,
        }) {
            Ok(()) => InstantSend::Sent,
            Err(mpsc::TrySendError::Full(InstantAudioCommand::Audio {
                samples,
                sample_rate,
                dropped_samples,
                ..
            })) => InstantSend::Busy(InstantBatch {
                samples,
                sample_rate,
                dropped_samples,
            }),
            Err(_) => {
                let _ = self.commands.send(WorkerCommand::DegradeInstant { id });
                InstantSend::Unavailable
            }
        }
    }

    fn degrade_instant(&self, id: DictationId) {
        let _ = self.commands.send(WorkerCommand::DegradeInstant { id });
    }

    fn cancel_incremental(&self, id: DictationId) -> Result<()> {
        self.recovery.interrupted(id.0);
        // Cancellation is visible before this FIFO command reaches the worker,
        // so queued stale audio is dropped without another Whisper invocation.
        self.cancellations.cancel(id);
        let _ = self
            .instant_audio
            .try_send(InstantAudioCommand::Cancel { id });
        self.commands
            .send(WorkerCommand::CancelIncremental { id })
            .map_err(|_| anyhow!("transcription worker is unavailable"))
    }

    fn shutdown(mut self) -> Result<()> {
        self.stop()
    }

    fn reconfigure_formatting(&self, formatting: WorkerFormatting) -> Result<()> {
        self.commands
            .send(WorkerCommand::ReconfigureFormatting(Box::new(formatting)))
            .map_err(|_| anyhow!("transcription worker is unavailable"))
    }

    fn reload_aliases(&self, aliases: Vec<LexiconEntry>) -> Result<()> {
        self.commands
            .send(WorkerCommand::ReloadAliases(aliases))
            .map_err(|_| anyhow!("transcription worker is unavailable"))
    }

    fn stop(&mut self) -> Result<()> {
        if self.thread.is_none() {
            return Ok(());
        }
        self.shutting_down.store(true, Ordering::Release);
        self.cancellations.cancel_active_formatting();
        let _ = self.commands.send(WorkerCommand::Shutdown);
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| anyhow!("transcription worker panicked"))?;
        }
        self.recovery.stop();
        Ok(())
    }
}

fn load_and_probe_resident<T, E>(
    loader: impl FnOnce() -> Result<T, E>,
    probe: impl FnOnce(&T) -> Result<(), E>,
) -> Result<T, E> {
    let resident = loader()?;
    probe(&resident)?;
    Ok(resident)
}

struct TranscriptionRequest {
    id: DictationId,
    released_at: Instant,
    audio: FinalAudioSource,
    language: String,
    audio_context: u32,
    formatting: WorkerFormatting,
    app_executable: Option<String>,
    timing: ReleaseTiming,
}

struct CancellationRegistry {
    state: Mutex<CancellationState>,
}

#[derive(Default)]
struct CancellationState {
    ids: HashSet<DictationId>,
    final_priorities: HashSet<DictationId>,
    formatting: HashMap<DictationId, CancellationToken>,
    partials: HashMap<DictationId, Arc<AtomicBool>>,
}

impl Default for CancellationRegistry {
    fn default() -> Self {
        Self {
            state: Mutex::new(CancellationState::default()),
        }
    }
}

impl CancellationRegistry {
    fn cancel(&self, id: DictationId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.ids.insert(id);
        if let Some(token) = state.formatting.get(&id) {
            token.cancel();
        }
        if let Some(abort) = state.partials.get(&id) {
            abort.store(true, Ordering::Release);
        }
    }

    fn is_cancelled(&self, id: DictationId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ids
            .contains(&id)
    }

    fn acknowledge(&self, id: DictationId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.ids.remove(&id);
        state.final_priorities.remove(&id);
        state.formatting.remove(&id);
        state.partials.remove(&id);
    }

    fn begin_partial(&self, id: DictationId) -> Arc<AtomicBool> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let abort = Arc::new(AtomicBool::new(
            state.ids.contains(&id) || state.final_priorities.contains(&id),
        ));
        state.partials.insert(id, Arc::clone(&abort));
        abort
    }

    fn end_partial(&self, id: DictationId) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .partials
            .remove(&id);
    }

    fn prioritize_final(&self, id: DictationId) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.final_priorities.insert(id);
        if let Some(abort) = state.partials.get(&id) {
            abort.store(true, Ordering::Release);
        }
    }

    fn begin_final(&self, id: DictationId) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .final_priorities
            .remove(&id);
    }

    fn clear_final_priority(&self, id: DictationId) {
        self.begin_final(id);
    }

    fn begin_formatting(&self, id: DictationId) -> CancellationToken {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let token = CancellationToken::new();
        if state.ids.contains(&id) {
            token.cancel();
        }
        state.formatting.insert(id, token.clone());
        token
    }

    fn end_formatting(&self, id: DictationId) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .formatting
            .remove(&id);
    }

    fn cancel_active_formatting(&self) {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for token in state.formatting.values() {
            token.cancel();
        }
        for abort in state.partials.values() {
            abort.store(true, Ordering::Release);
        }
    }
}

fn worker_job_cancelled(
    cancellations: &CancellationRegistry,
    shutting_down: &AtomicBool,
    id: DictationId,
) -> bool {
    shutting_down.load(Ordering::Acquire) || cancellations.is_cancelled(id)
}

impl Drop for TranscriptionWorker {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

enum WorkerCommand {
    TranscribePartial {
        plan: phorminx_app::incremental::ChunkPlan,
        clip: AudioClip,
        language: String,
        silence_threshold: f32,
        ownership_acknowledger: OwnershipAcknowledger,
    },
    Transcribe {
        id: DictationId,
        released_at: Instant,
        audio: Box<FinalAudioSource>,
        language: String,
        audio_context: u32,
        formatting: WorkerFormatting,
        app_executable: Option<String>,
        timing: ReleaseTiming,
    },
    CancelIncremental {
        id: DictationId,
    },
    DegradeInstant {
        id: DictationId,
    },
    ReloadAliases(Vec<LexiconEntry>),
    ReconfigureFormatting(Box<WorkerFormatting>),
    Shutdown,
}

struct WorkerResult {
    id: DictationId,
    result: Result<ProcessedTranscript, String>,
}

enum WorkerEvent {
    PartialCompleted {
        id: DictationId,
        sequence: u32,
        succeeded: bool,
        /// Absolute 16 kHz frontier backed by transcript text owned by the
        /// worker. Capture may reclaim older audio only after this ack.
        committed_through: Option<u64>,
        /// Earliest absolute 16 kHz sample needed by the next bounded repair
        /// pass. `None` returns scheduling to the ordinary overlap window.
        repair_from: Option<u64>,
        /// True once the Accurate worker owns at least one non-annotation
        /// transcript token for this dictation.
        recognized_speech: bool,
        compute_time: Duration,
        audio_duration: Duration,
    },
    /// Vosk has transferred ownership of every finalized endpoint through this
    /// absolute canonical sample. The main loop may now evict that audio.
    /// Recognized text so far for the overlay; never persisted.
    LivePreview {
        id: DictationId,
        text: String,
    },
    InstantCommitted {
        id: DictationId,
        committed_through: u64,
    },
    /// The live decoder cannot safely continue. The app stops capture while
    /// the committed prefix and retained tail are still available to the final
    /// recovery path.
    InstantDegraded {
        id: DictationId,
        reason: &'static str,
    },
    CleanupStarted {
        id: DictationId,
    },
    Completed(Box<WorkerResult>),
}

struct PartialAccumulator {
    text: String,
    stable_end: Duration,
    accepted_through: Duration,
    /// Earliest audio that was observed but could not be accepted
    /// contiguously. Once present, later partials cannot advance past it and
    /// the final pass resumes here.
    unresolved_from: Option<Duration>,
    timestamp_stable: bool,
    last_boundary: Option<BoundaryKind>,
    next_sequence: u32,
    partial_compute_time: Duration,
    model_load_time: Duration,
    degraded: Option<&'static str>,
    /// Latest forced-edge hypothesis. It remains replaceable until a later
    /// decode with right context confirms its lexical boundary.
    provisional: Option<AccurateHypothesis>,
}

struct AccurateHypothesis {
    text: String,
    commit_through: Duration,
    range: phorminx_app::incremental::TimeRange,
}

const ACCURATE_REPAIR_OVERLAP_SAMPLES: u64 = 16_000 * 2;
const MAX_ACCURATE_LIVE_REPAIR_SAMPLES: u64 = 16_000 * 12;

fn drain_instant_audio(
    recognizer: &LoadedRecognizer,
    receiver: &Receiver<InstantAudioCommand>,
    sessions: &mut HashMap<DictationId, InstantSession>,
    results: &Sender<WorkerEvent>,
) {
    let LoadedRecognizer::Instant { model, .. } = recognizer else {
        while receiver.try_recv().is_ok() {}
        return;
    };
    while let Ok(command) = receiver.try_recv() {
        match command {
            InstantAudioCommand::Begin {
                id,
                sample_rate,
                ownership_acknowledger,
            } => {
                if sessions.contains_key(&id) {
                    continue;
                }
                let created_at = Instant::now();
                let created = model.session(sample_rate);
                eprintln!(
                    "dictation_id={} state=Listening event=instant_session_created ms={}",
                    id.0,
                    created_at.elapsed().as_millis()
                );
                match created {
                    Ok(recognizer) => {
                        sessions.insert(
                            id,
                            InstantSession {
                                recognizer,
                                sample_rate,
                                accepted_through: 0,
                                decoder_origin: 0,
                                inference_time: Duration::ZERO,
                                degraded: false,
                                continuity_prefix: Vec::new(),
                                checkpoint_count: 0,
                                ownership: InstantTranscriptOwnership::default(),
                                uncommitted_audio: Vec::new(),
                                ownership_acknowledger: Some(ownership_acknowledger),
                                preview: InstantPreview::default(),
                            },
                        );
                    }
                    Err(_) => {
                        eprintln!(
                            "dictation_id={} state=Listening event=instant_session_degraded reason=create_failed",
                            id.0
                        );
                        let _ = results.send(WorkerEvent::InstantDegraded {
                            id,
                            reason: "create_failed",
                        });
                    }
                }
            }
            InstantAudioCommand::Audio {
                id,
                start_sample,
                samples,
                sample_rate,
                dropped_samples,
            } => {
                let Some(session) = sessions.get_mut(&id) else {
                    continue;
                };
                if sample_rate != session.sample_rate
                    || dropped_samples != 0
                    || start_sample != session.accepted_through
                {
                    mark_instant_degraded(session, id, "non_contiguous_audio", results);
                    continue;
                }
                if session.degraded {
                    continue;
                }
                let started = Instant::now();
                let accepted = session.recognizer.accept_f32(&samples);
                let accept_time = started.elapsed();
                session.inference_time += accept_time;
                if accept_time > SLOW_INSTANT_STEP {
                    eprintln!(
                        "dictation_id={} state=Listening event=instant_accept_slow ms={} samples={}",
                        id.0,
                        accept_time.as_millis(),
                        samples.len()
                    );
                }
                match accepted {
                    Ok(outcome) => {
                        let absolute_accepted = session
                            .decoder_origin
                            .saturating_add(outcome.accepted_through);
                        let expected = start_sample.saturating_add(samples.len() as u64);
                        if absolute_accepted != expected {
                            mark_instant_degraded(session, id, "sample_accounting", results);
                            continue;
                        }
                        let remaining = 2_048usize.saturating_sub(session.continuity_prefix.len());
                        session
                            .continuity_prefix
                            .extend_from_slice(&samples[..samples.len().min(remaining)]);
                        session.accepted_through = absolute_accepted;
                        session.uncommitted_audio.extend_from_slice(&samples);
                        if let Some(endpoint) = outcome.endpoint {
                            let start =
                                session.decoder_origin.saturating_add(endpoint.start_sample);
                            let end = session.decoder_origin.saturating_add(endpoint.end_sample);
                            // An empty successful native result is an ordinary
                            // endpoint (silence, room noise, or no decoded words).
                            // Audio energy is not evidence of a decoder failure.
                            let safe = start == session.ownership.committed_through
                                && commit_instant_text(session, id, end, &endpoint.text, results)
                                    .is_ok();
                            if !safe {
                                mark_instant_degraded(session, id, "unsafe_endpoint", results);
                            } else {
                                session.uncommitted_audio.clear();
                            }
                        }
                        if !session.degraded
                            && instant_rollover_due(
                                session.accepted_through,
                                session.ownership.committed_through,
                            )
                            && force_instant_rollover(model, session, id, results).is_err()
                        {
                            mark_instant_degraded(session, id, "rollover_failed", results);
                        }
                        send_instant_preview(session, id, results);
                    }
                    Err(_) => {
                        mark_instant_degraded(session, id, "decoder_failed", results);
                    }
                }
            }
            InstantAudioCommand::Cancel { id } => {
                sessions.remove(&id);
            }
        }
    }
}

fn mark_instant_degraded(
    session: &mut InstantSession,
    id: DictationId,
    reason: &'static str,
    results: &Sender<WorkerEvent>,
) {
    if session.degraded {
        return;
    }
    session.degraded = true;
    eprintln!(
        "dictation_id={} state=Listening event=instant_session_degraded reason={reason}",
        id.0
    );
    let _ = results.send(WorkerEvent::InstantDegraded { id, reason });
}

fn instant_rollover_due(accepted_through: u64, committed_through: u64) -> bool {
    accepted_through.saturating_sub(committed_through) >= INSTANT_ROLLOVER_TARGET_SAMPLES
}

fn commit_instant_text(
    session: &mut InstantSession,
    id: DictationId,
    through: u64,
    text: &str,
    results: &Sender<WorkerEvent>,
) -> Result<(), &'static str> {
    if through > session.accepted_through {
        return Err("instant transcript frontier exceeds accepted audio");
    }
    if publish_instant_commit(
        &mut session.ownership,
        &mut session.checkpoint_count,
        id,
        through,
        text,
        results,
    )? && let Some(acknowledger) = &session.ownership_acknowledger
    {
        acknowledger.acknowledge(through);
    }
    Ok(())
}

fn publish_instant_commit(
    ownership: &mut InstantTranscriptOwnership,
    checkpoint_count: &mut u64,
    id: DictationId,
    through: u64,
    text: &str,
    results: &Sender<WorkerEvent>,
) -> Result<bool, &'static str> {
    let committed = ownership.commit(through, text)?;
    if committed {
        *checkpoint_count = checkpoint_count.saturating_add(1);
        let _ = results.send(WorkerEvent::InstantCommitted {
            id,
            committed_through: through,
        });
    }
    Ok(committed)
}

struct InstantRolloverPlan {
    committed_through: u64,
    stable_text: String,
    replay_offset: usize,
}

fn plan_instant_rollover(
    decoder_origin: u64,
    prior_committed: u64,
    accepted_through: u64,
    uncommitted_samples: usize,
    terminal: &VoskFinalizedSegment,
) -> Result<InstantRolloverPlan, phorminx_vosk::VoskError> {
    if terminal.start_sample.saturating_add(decoder_origin) != prior_committed
        || terminal.end_sample.saturating_add(decoder_origin) != accepted_through
        || uncommitted_samples as u64 != accepted_through.saturating_sub(prior_committed)
    {
        return Err(phorminx_vosk::VoskError::SampleAccountingOverflow);
    }
    let stable_cutoff = accepted_through.saturating_sub(INSTANT_ROLLOVER_OVERLAP_SAMPLES);
    let stable_words = terminal
        .words
        .iter()
        .take_while(|word| decoder_origin.saturating_add(word.end_sample) <= stable_cutoff)
        .collect::<Vec<_>>();
    let committed_through = if let Some(last_stable) = stable_words.last() {
        decoder_origin.saturating_add(last_stable.end_sample)
    } else if terminal.text.trim().is_empty() {
        // A successful empty FinalResult also owns decoded coverage. Preserve
        // the ordinary overlap, but do not turn long ambient audio into an
        // artificial native decoder error merely because it has no words.
        stable_cutoff
    } else if let Some(first_word) = terminal.words.first() {
        // Speech can begin only near the rollover deadline. Preserve the
        // complete first word, including one crossing the overlap boundary,
        // while acknowledging the leading interval with no decoded words.
        stable_cutoff.min(decoder_origin.saturating_add(first_word.start_sample))
    } else {
        return Err(phorminx_vosk::VoskError::DecoderFailed);
    };
    if committed_through <= prior_committed || committed_through > stable_cutoff {
        return Err(phorminx_vosk::VoskError::SampleAccountingOverflow);
    }
    let stable_text = stable_words
        .iter()
        .map(|word| word.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let replay_offset = usize::try_from(committed_through - prior_committed)
        .map_err(|_| phorminx_vosk::VoskError::SampleAccountingOverflow)?;
    if uncommitted_samples.saturating_sub(replay_offset) as u64 >= INSTANT_ROLLOVER_TARGET_SAMPLES {
        return Err(phorminx_vosk::VoskError::DecoderFailed);
    }
    Ok(InstantRolloverPlan {
        committed_through,
        stable_text,
        replay_offset,
    })
}

fn force_instant_rollover(
    model: &VoskModel,
    session: &mut InstantSession,
    id: DictationId,
    results: &Sender<WorkerEvent>,
) -> Result<(), phorminx_vosk::VoskError> {
    // Construct the replacement first. If allocation fails, the current
    // decoder and every byte of uncommitted audio remain available for release
    // recovery.
    let replacement = model.session(session.sample_rate)?;
    let prior_committed = session.ownership.committed_through;
    let previous = std::mem::replace(&mut session.recognizer, replacement);
    let started = Instant::now();
    let terminal = previous.finish()?;
    session.inference_time = session.inference_time.saturating_add(started.elapsed());
    let absolute_end = session.decoder_origin.saturating_add(terminal.end_sample);
    let plan = plan_instant_rollover(
        session.decoder_origin,
        prior_committed,
        session.accepted_through,
        session.uncommitted_audio.len(),
        &terminal,
    )?;
    let replay = session.uncommitted_audio[plan.replay_offset..].to_vec();

    commit_instant_text(
        session,
        id,
        plan.committed_through,
        &plan.stable_text,
        results,
    )
    .map_err(|_| phorminx_vosk::VoskError::SampleAccountingOverflow)?;
    session.uncommitted_audio.clear();
    session.decoder_origin = plan.committed_through;
    session.accepted_through = plan.committed_through;

    // Re-read the uncommitted lexical boundary in the replacement decoder.
    // Any endpoint produced during replay owns its exact range and can advance
    // the ACK; otherwise the replay remains bounded for the next rollover or
    // release.
    for batch in replay.chunks(VOSK_FEED_BATCH_SAMPLES) {
        let started = Instant::now();
        let outcome = session.recognizer.accept_f32(batch)?;
        session.inference_time = session.inference_time.saturating_add(started.elapsed());
        session.accepted_through = session
            .decoder_origin
            .saturating_add(outcome.accepted_through);
        session.uncommitted_audio.extend_from_slice(batch);
        if let Some(endpoint) = outcome.endpoint {
            let start = session.decoder_origin.saturating_add(endpoint.start_sample);
            let end = session.decoder_origin.saturating_add(endpoint.end_sample);
            if start != session.ownership.committed_through {
                return Err(phorminx_vosk::VoskError::DecoderFailed);
            }
            commit_instant_text(session, id, end, &endpoint.text, results)
                .map_err(|_| phorminx_vosk::VoskError::SampleAccountingOverflow)?;
            session.uncommitted_audio.clear();
        }
    }
    if session.accepted_through != absolute_end {
        return Err(phorminx_vosk::VoskError::SampleAccountingOverflow);
    }
    Ok(())
}

fn transcribe_instant_final(
    model: &VoskModel,
    session: Option<InstantSession>,
    clip: &AudioClip,
    id: DictationId,
    minimum_rms: f32,
) -> Result<Transcript, phorminx_vosk::VoskError> {
    let mut session = match session {
        Some(session)
            if !session.degraded
                && instant_stream_is_continuous(
                    session.accepted_through,
                    session.sample_rate,
                    &session.continuity_prefix,
                    clip,
                ) =>
        {
            session
        }
        _ => {
            eprintln!(
                "dictation_id={} state=Transcribing event=instant_recovery path=full_clip",
                id.0
            );
            return transcribe_instant_full_clip(model, clip, minimum_rms);
        }
    };

    let accepted_at_clip_rate = tail_start_at_clip_rate(
        session.accepted_through,
        session.sample_rate,
        clip.sample_rate,
    );
    if accepted_at_clip_rate < clip.samples.len() {
        let native_tail = phorminx_audio::resample(
            &clip.samples[accepted_at_clip_rate..],
            clip.sample_rate,
            session.sample_rate,
        )
        .map_err(|_| phorminx_vosk::VoskError::DecoderFailed)?;
        for batch in native_tail.chunks(VOSK_FEED_BATCH_SAMPLES) {
            let started = Instant::now();
            let outcome = session.recognizer.accept_f32(batch)?;
            session.inference_time += started.elapsed();
            session.accepted_through = session
                .decoder_origin
                .saturating_add(outcome.accepted_through);
            if let Some(endpoint) = outcome.endpoint {
                let start = session.decoder_origin.saturating_add(endpoint.start_sample);
                let end = session.decoder_origin.saturating_add(endpoint.end_sample);
                if start != session.ownership.committed_through
                    || session.ownership.commit(end, &endpoint.text).is_err()
                {
                    return transcribe_instant_full_clip(model, clip, minimum_rms);
                }
            }
        }
    }
    let started = Instant::now();
    let terminal = session.recognizer.finish()?;
    session.inference_time += started.elapsed();
    let start = session.decoder_origin.saturating_add(terminal.start_sample);
    let end = session.decoder_origin.saturating_add(terminal.end_sample);
    if start != session.ownership.committed_through
        || session.ownership.commit(end, &terminal.text).is_err()
    {
        return transcribe_instant_full_clip(model, clip, minimum_rms);
    }
    let text = session.ownership.text;
    Ok(Transcript {
        text,
        backend: "vosk",
        model_load_time: model.load_time(),
        inference_time: session.inference_time,
        audio_duration: clip.duration(),
    })
}

fn transcribe_instant_full_clip(
    model: &VoskModel,
    clip: &AudioClip,
    _minimum_rms: f32,
) -> Result<Transcript, phorminx_vosk::VoskError> {
    let mut recognizer = model.session(clip.sample_rate)?;
    let started = Instant::now();
    let mut text = String::new();
    for batch in clip.samples.chunks(VOSK_FEED_BATCH_SAMPLES) {
        let outcome = recognizer.accept_f32(batch)?;
        if let Some(endpoint) = outcome.endpoint {
            append_owned_text(&mut text, &endpoint.text);
        }
    }
    let terminal = recognizer.finish()?;
    append_owned_text(&mut text, &terminal.text);
    Ok(Transcript {
        text,
        backend: "vosk",
        model_load_time: model.load_time(),
        inference_time: started.elapsed(),
        audio_duration: clip.duration(),
    })
}

fn instant_stream_is_continuous(
    accepted_samples: u64,
    accepted_sample_rate: u32,
    continuity_prefix: &[f32],
    clip: &AudioClip,
) -> bool {
    if accepted_sample_rate == 0 {
        return false;
    }
    let maximum_native_samples = (clip.samples.len() as u128)
        .saturating_mul(u128::from(accepted_sample_rate))
        .div_ceil(u128::from(clip.sample_rate));
    let edge_tolerance = 2;
    if u128::from(accepted_samples) > maximum_native_samples.saturating_add(edge_tolerance) {
        return false;
    }
    if accepted_samples == 0 {
        return continuity_prefix.is_empty();
    }
    if continuity_prefix.is_empty() {
        return false;
    }
    let Ok(expected) =
        phorminx_audio::resample(&clip.samples, clip.sample_rate, accepted_sample_rate)
    else {
        return false;
    };
    let length = continuity_prefix.len().min(expected.len());
    if length < 64 {
        return false;
    }
    let observed = &continuity_prefix[..length];
    let expected = &expected[..length];
    let observed_energy = observed.iter().map(|sample| sample * sample).sum::<f32>();
    let expected_energy = expected.iter().map(|sample| sample * sample).sum::<f32>();
    if observed_energy < 1e-6 && expected_energy < 1e-6 {
        return true;
    }
    if observed_energy < 1e-6 || expected_energy < 1e-6 {
        return false;
    }
    let correlation = observed
        .iter()
        .zip(expected)
        .map(|(left, right)| left * right)
        .sum::<f32>()
        / (observed_energy * expected_energy).sqrt();
    correlation >= 0.70
}

fn tail_start_at_clip_rate(
    accepted_samples: u64,
    accepted_sample_rate: u32,
    clip_sample_rate: u32,
) -> usize {
    let accepted_seconds = accepted_samples as f64 / f64::from(accepted_sample_rate);
    (accepted_seconds * f64::from(clip_sample_rate)).floor() as usize
}

fn transcribe_extended_instant(
    model: &VoskModel,
    session: Option<InstantSession>,
    audio: &mut ExtendedCapturedAudio,
    stats: FinalAudioStats,
    id: DictationId,
    minimum_rms: f32,
) -> Result<Transcript, String> {
    let retained_from = audio.retained_from();
    transcribe_extended_instant_with_source(
        model,
        session,
        retained_from,
        stats,
        id,
        minimum_rms,
        |range| audio.snapshot(range).map_err(|error| error.to_string()),
    )
}

fn transcribe_extended_instant_with_source(
    model: &VoskModel,
    session: Option<InstantSession>,
    retained_from: u64,
    stats: FinalAudioStats,
    id: DictationId,
    minimum_rms: f32,
    mut snapshot: impl FnMut(SampleRange) -> Result<phorminx_session::AudioSpan, String>,
) -> Result<Transcript, String> {
    if retained_from > stats.total_samples {
        return Err("Instant retained-audio frontier exceeds captured audio".to_owned());
    }
    let Some(mut session) = session else {
        if retained_from != 0 {
            return Err("Instant committed text is unavailable for retained audio".to_owned());
        }
        return transcribe_instant_sequential(
            model,
            retained_from,
            stats,
            0,
            String::new(),
            minimum_rms,
            &mut snapshot,
        );
    };
    if session.ownership.committed_through < retained_from
        || session.ownership.committed_through > session.accepted_through
        || session.accepted_through > stats.total_samples
    {
        return Err("Instant transcript/audio ownership is inconsistent".to_owned());
    }
    if session.degraded || session.sample_rate != WHISPER_SAMPLE_RATE {
        eprintln!(
            "dictation_id={} state=Transcribing event=instant_recovery path=retained_tail reason=stream_degraded",
            id.0
        );
        let start = session.ownership.committed_through;
        return transcribe_instant_sequential(
            model,
            retained_from,
            stats,
            start,
            session.ownership.text,
            minimum_rms,
            &mut snapshot,
        );
    }

    let recovery_start = session.ownership.committed_through;
    let recovery_prefix = session.ownership.text.clone();
    let streamed = (|| -> Result<Transcript, String> {
        if session.accepted_through < stats.total_samples {
            let range = SampleRange::new(session.accepted_through, stats.total_samples)
                .map_err(|error| error.to_string())?;
            let tail = snapshot(range)?;
            for batch in tail.samples().chunks(VOSK_FEED_BATCH_SAMPLES) {
                let started = Instant::now();
                let outcome = session
                    .recognizer
                    .accept_f32(batch)
                    .map_err(|error| error.to_string())?;
                session.inference_time = session.inference_time.saturating_add(started.elapsed());
                session.accepted_through = session
                    .decoder_origin
                    .saturating_add(outcome.accepted_through);
                if let Some(endpoint) = outcome.endpoint {
                    let start = session.decoder_origin.saturating_add(endpoint.start_sample);
                    let end = session.decoder_origin.saturating_add(endpoint.end_sample);
                    if start != session.ownership.committed_through {
                        return Err("Instant final endpoint is non-contiguous".to_owned());
                    }
                    session
                        .ownership
                        .commit(end, &endpoint.text)
                        .map_err(str::to_owned)?;
                }
            }
            if session.accepted_through != stats.total_samples {
                return Err("Instant final-tail sample accounting diverged".to_owned());
            }
        }
        let started = Instant::now();
        let terminal = session
            .recognizer
            .finish()
            .map_err(|error| error.to_string())?;
        session.inference_time = session.inference_time.saturating_add(started.elapsed());
        let start = session.decoder_origin.saturating_add(terminal.start_sample);
        let end = session.decoder_origin.saturating_add(terminal.end_sample);
        if start != session.ownership.committed_through || end != stats.total_samples {
            return Err("Instant terminal segment is non-contiguous".to_owned());
        }
        session
            .ownership
            .commit(end, &terminal.text)
            .map_err(str::to_owned)?;
        Ok(Transcript {
            text: session.ownership.text,
            backend: "vosk",
            model_load_time: model.load_time(),
            inference_time: session.inference_time,
            audio_duration: Duration::from_secs_f64(stats.total_samples as f64 / 16_000.0),
        })
    })();
    match streamed {
        Ok(transcript) => Ok(transcript),
        Err(error) => {
            eprintln!(
                "dictation_id={} state=Transcribing event=instant_recovery path=retained_tail reason=stream_finalization_failed error={error}",
                id.0
            );
            transcribe_instant_sequential(
                model,
                retained_from,
                stats,
                recovery_start,
                recovery_prefix,
                minimum_rms,
                &mut snapshot,
            )
        }
    }
}

fn transcribe_instant_sequential(
    model: &VoskModel,
    retained_from: u64,
    stats: FinalAudioStats,
    start_sample: u64,
    mut text: String,
    _minimum_rms: f32,
    mut snapshot: impl FnMut(SampleRange) -> Result<phorminx_session::AudioSpan, String>,
) -> Result<Transcript, String> {
    const RECOVERY_CHUNK_SAMPLES: u64 = 16_000 * 30;
    if start_sample < retained_from || start_sample > stats.total_samples {
        return Err("Instant recovery requested unavailable audio".to_owned());
    }
    let mut recognizer = model.session(16_000).map_err(|error| error.to_string())?;
    let started = Instant::now();
    for_each_bounded_range_from(
        start_sample,
        stats.total_samples,
        RECOVERY_CHUNK_SAMPLES,
        |range| {
            let span = snapshot(range)?;
            for batch in span.samples().chunks(VOSK_FEED_BATCH_SAMPLES) {
                let outcome = recognizer
                    .accept_f32(batch)
                    .map_err(|error| error.to_string())?;
                if let Some(endpoint) = outcome.endpoint {
                    append_owned_text(&mut text, &endpoint.text);
                }
            }
            Ok(())
        },
    )?;
    let terminal = recognizer.finish().map_err(|error| error.to_string())?;
    append_owned_text(&mut text, &terminal.text);
    Ok(Transcript {
        text,
        backend: "vosk",
        model_load_time: model.load_time(),
        inference_time: started.elapsed(),
        audio_duration: Duration::from_secs_f64(stats.total_samples as f64 / 16_000.0),
    })
}

fn for_each_bounded_range_from(
    start_sample: u64,
    total_samples: u64,
    maximum_samples: u64,
    mut visit: impl FnMut(SampleRange) -> Result<(), String>,
) -> Result<(), String> {
    if maximum_samples == 0 {
        return Err("bounded audio traversal requires a non-zero chunk size".to_owned());
    }
    if start_sample > total_samples {
        return Err("bounded audio traversal starts beyond captured audio".to_owned());
    }
    let mut cursor = start_sample;
    while cursor < total_samples {
        let end = total_samples.min(cursor.saturating_add(maximum_samples));
        visit(SampleRange::new(cursor, end).map_err(|error| error.to_string())?)?;
        cursor = end;
    }
    Ok(())
}

#[cfg(test)]
fn for_each_bounded_range(
    total_samples: u64,
    maximum_samples: u64,
    visit: impl FnMut(SampleRange) -> Result<(), String>,
) -> Result<(), String> {
    for_each_bounded_range_from(0, total_samples, maximum_samples, visit)
}

impl Default for PartialAccumulator {
    fn default() -> Self {
        Self {
            text: String::new(),
            stable_end: Duration::ZERO,
            accepted_through: Duration::ZERO,
            unresolved_from: None,
            timestamp_stable: false,
            last_boundary: None,
            next_sequence: 0,
            partial_compute_time: Duration::ZERO,
            model_load_time: Duration::ZERO,
            degraded: None,
            provisional: None,
        }
    }
}

fn process_partial_transcription(
    recognizer: &WhisperRecognizer,
    sessions: &mut HashMap<DictationId, PartialAccumulator>,
    plan: phorminx_app::incremental::ChunkPlan,
    clip: AudioClip,
    language: &str,
    silence_threshold: f32,
    abort: &Arc<AtomicBool>,
) -> WorkerEvent {
    let audio_duration = clip.duration();
    let accumulator = sessions.entry(plan.id).or_default();
    let accepted_before = accumulator.accepted_through;
    let mut compute_time = Duration::ZERO;
    let succeeded = if plan.sequence != accumulator.next_sequence {
        accumulator.degraded = Some("sequence_gap");
        false
    } else if (plan.sequence == 0) != plan.start_overlap.is_none() {
        accumulator.degraded = Some("boundary_mismatch");
        false
    } else {
        accumulator.degraded = None;
        let options = TranscriptionOptions {
            language: Some(language),
            thread_count: None,
            audio_context: None,
        };
        let (recognition, measured) = WallComputeClock.measure(|| {
            // Each overlapping audio window already carries acoustic context.
            // Refeeding the accumulated transcript makes Whisper repeat old
            // paragraphs and can substantially delay otherwise healthy calls.
            recognizer.transcribe_detailed(&clip, &options, None, Some(abort))
        });
        compute_time = measured;
        accumulator.partial_compute_time = accumulator
            .partial_compute_time
            .saturating_add(compute_time);
        match recognition {
            Ok(mut detailed) => {
                let transcript = &mut detailed.transcript;
                transcript.text = strip_known_non_speech_annotations(&transcript.text);
                append_timestamp_stable_segments(
                    accumulator,
                    plan,
                    &clip,
                    &detailed.segments,
                    silence_threshold,
                );
                if accumulator.degraded == Some("timestamp_repair_exhausted") {
                    let (repaired, repair_time) = WallComputeClock.measure(|| {
                        repair_accurate_chunk(recognizer, accumulator, plan, &clip, &options, abort)
                    });
                    compute_time = compute_time.saturating_add(repair_time);
                    accumulator.partial_compute_time =
                        accumulator.partial_compute_time.saturating_add(repair_time);
                    if let Err(error) = repaired {
                        eprintln!(
                            "dictation_id={} state=Listening event=accurate_chunk_retry_failed error={error}",
                            plan.id.0
                        );
                    }
                    // The next partial retries unresolved audio. A timestamp
                    // disagreement is not a terminal decoder failure.
                    accumulator.degraded = None;
                }
                accumulator.timestamp_stable = true;
                accumulator.stable_end = plan.stable_end;
                // Text was admitted by absolute timestamp and ends no later
                // than the tail start, so final assembly concatenates rather
                // than requiring a duplicated lexical overlap.
                accumulator.last_boundary = Some(BoundaryKind::Silence);
                accumulator.next_sequence = accumulator.next_sequence.saturating_add(1);
                accumulator.model_load_time = transcript.model_load_time;
                true
            }
            Err(WhisperError::Aborted) => false,
            Err(_) => {
                accumulator.degraded = Some("partial_recognition_failed");
                false
            }
        }
    };

    let committed_through = (succeeded && accumulator.accepted_through > accepted_before)
        .then(|| canonical_sample(accumulator.accepted_through));
    let repair_from = succeeded
        .then_some(accumulator.unresolved_from)
        .flatten()
        .map(canonical_sample)
        .map(|frontier| frontier.saturating_sub(ACCURATE_REPAIR_OVERLAP_SAMPLES));

    WorkerEvent::PartialCompleted {
        id: plan.id,
        sequence: plan.sequence,
        succeeded,
        committed_through,
        repair_from,
        recognized_speech: !accumulator.text.trim().is_empty(),
        compute_time,
        audio_duration,
    }
}

fn accurate_repair_window(
    clip_start: u64,
    sample_count: usize,
    accepted_through: u64,
) -> Option<SampleRange> {
    let clip_end = clip_start.checked_add(u64::try_from(sample_count).ok()?)?;
    let start = clip_start.max(accepted_through.saturating_sub(ACCURATE_REPAIR_OVERLAP_SAMPLES));
    let end = start
        .checked_add(MAX_ACCURATE_LIVE_REPAIR_SAMPLES)?
        .min(clip_end);
    if end <= accepted_through {
        return None;
    }
    SampleRange::new(start, end).ok()
}

fn repair_accurate_chunk(
    recognizer: &WhisperRecognizer,
    accumulator: &mut PartialAccumulator,
    plan: phorminx_app::incremental::ChunkPlan,
    clip: &AudioClip,
    options: &TranscriptionOptions<'_>,
    abort: &Arc<AtomicBool>,
) -> Result<(), WhisperError> {
    // Whisper segment timestamps are approximate. Once repeated timestamp
    // alignment stops making progress, recognize a bounded independent chunk
    // using the same transcript acceptance policy as a final decode. Preserve
    // every returned word and retain the decoded right edge for continuation.
    let clip_start = canonical_sample(plan.range.start);
    let Some(range) = accurate_repair_window(
        clip_start,
        clip.samples.len(),
        canonical_sample(accumulator.accepted_through),
    ) else {
        return Ok(());
    };
    let offset = (range.start() - clip_start) as usize;
    let length = range.len() as usize;
    let end = range.end();
    let repair_clip = AudioClip {
        samples: clip.samples[offset..offset + length].to_vec(),
        sample_rate: clip.sample_rate,
    };
    let result = recognizer.transcribe_detailed(&repair_clip, options, None, Some(abort))?;
    let text = strip_known_non_speech_annotations(&result.transcript.text);
    // A successful empty decode is a no-words result, not a decoder error.
    // RMS alone cannot establish that speech exists in ambient noise.
    accumulator.text = reconcile_accurate_repair(
        &accumulator.text,
        &text,
        range.start() < canonical_sample(accumulator.accepted_through),
        || {
            // If timestamps and text cannot prove an overlapping seam, decode
            // only audio not yet owned by text. Do not append both renderings
            // or guess how many repeated words should be deleted.
            let unowned_offset =
                canonical_sample(accumulator.accepted_through).saturating_sub(clip_start) as usize;
            let unowned_end = (end - clip_start) as usize;
            let unowned = AudioClip {
                samples: clip.samples[unowned_offset..unowned_end].to_vec(),
                sample_rate: clip.sample_rate,
            };
            let decoded = recognizer.transcribe_detailed(&unowned, options, None, Some(abort))?;
            Ok::<_, WhisperError>(strip_known_non_speech_annotations(&decoded.transcript.text))
        },
    )?;
    // All returned text is owned through the chunk end. Capture reclamation
    // independently retains two seconds before this frontier, so the next
    // normal decode can reconcile a word straddling the physical cut.
    accumulator.accepted_through = accumulator.accepted_through.max(canonical_duration(end));
    accumulator.unresolved_from = Some(accumulator.accepted_through);
    accumulator.provisional = None;
    Ok(())
}

fn append_timestamp_stable_segments(
    accumulator: &mut PartialAccumulator,
    plan: phorminx_app::incremental::ChunkPlan,
    clip: &AudioClip,
    segments: &[phorminx_whisper::TimedSegment],
    silence_threshold: f32,
) {
    const TIMESTAMP_JITTER_SAMPLES: u64 = 16_000 / 20; // 50 ms

    // Uncertainty is retried from retained canonical audio on every partial.
    // It is deliberately not a permanent latch: ordinary Whisper timestamp
    // drift and a segment crossing a forced boundary must not freeze an
    // otherwise healthy hours-long session.
    accumulator.unresolved_from = None;
    // A forced cut has no acoustic evidence that the right-edge word is
    // complete. Keep the final two seconds provisional until a later decode
    // supplies that much right context. This is also what makes the capture
    // layer's retained repair overlap semantically necessary rather than just
    // resident-but-unused audio.
    let guarded_end = if plan.boundary == BoundaryKind::Forced {
        plan.stable_end
            .saturating_sub(canonical_duration(ACCURATE_REPAIR_OVERLAP_SAMPLES))
    } else {
        plan.stable_end
    };
    let guarded_end_sample = canonical_sample(guarded_end);
    let clip_start_sample = canonical_sample(plan.range.start);
    let clip_end_sample = clip_start_sample.saturating_add(clip.samples.len() as u64);
    let mut frontier = canonical_sample(accumulator.accepted_through);

    let current_hypothesis = validated_chunk_hypothesis(
        plan,
        clip,
        segments,
        silence_threshold,
        TIMESTAMP_JITTER_SAMPLES,
    );
    if let (Some(previous), Some(current)) =
        (accumulator.provisional.take(), current_hypothesis.as_ref())
        && previous.commit_through > accumulator.accepted_through
        && hypothesis_is_confirmed(&previous, current, plan.range)
        && let Some(merged) = merge_confirmed_hypothesis(&accumulator.text, &previous.text)
    {
        accumulator.text = merged;
        frontier = frontier.max(canonical_sample(previous.commit_through));
    }
    accumulator.provisional = (plan.boundary == BoundaryKind::Forced)
        .then(|| {
            current_hypothesis.map(|text| AccurateHypothesis {
                text,
                commit_through: plan.range.end,
                range: plan.range,
            })
        })
        .flatten();

    for segment in segments {
        let absolute_start = clip_start_sample.saturating_add(canonical_sample(segment.start));
        let absolute_end = clip_start_sample.saturating_add(canonical_sample(segment.end));
        if absolute_end <= frontier || absolute_end <= absolute_start {
            continue;
        }

        // The forced-boundary guard keeps an incomplete right-edge segment in
        // the repair window. A later chunk re-decodes it with right context.
        if absolute_end > guarded_end_sample {
            accumulator.unresolved_from = Some(canonical_duration(frontier));
            break;
        }

        if absolute_start > frontier {
            let gap = absolute_start.saturating_sub(frontier);
            let gap_is_alignment_jitter = gap <= TIMESTAMP_JITTER_SAMPLES;
            let gap_is_silence = range_is_low_energy(
                clip,
                clip_start_sample,
                frontier,
                absolute_start,
                silence_threshold,
            );
            if !gap_is_alignment_jitter && !gap_is_silence {
                accumulator.unresolved_from = Some(canonical_duration(frontier));
                break;
            }
            // Explicitly validated silence (or sub-frame timestamp jitter) is
            // represented coverage even though it contributes no text.
            frontier = absolute_start;
        }

        let text = strip_known_non_speech_annotations(&segment.text);
        let text = text.trim();
        let body_start = absolute_start.max(frontier);
        let body_is_silence = range_is_low_energy(
            clip,
            clip_start_sample,
            body_start,
            absolute_end,
            silence_threshold,
        );
        if text.is_empty() && !body_is_silence {
            // Removing a known annotation (or receiving an empty segment)
            // must not turn energetic audio into deletable coverage.
            accumulator.unresolved_from = Some(canonical_duration(frontier));
            break;
        }
        if !text.is_empty() && body_is_silence {
            // Whisper text over measured silence is a hallucination. Treat the
            // audio as explicit silent coverage, but never own the text.
            frontier = frontier.max(absolute_end);
            continue;
        }
        if !text.is_empty() {
            if absolute_start < frontier {
                // A crossing segment includes already-owned audio. Appending
                // the entire segment on a failed seam duplicates that audio's
                // words irreversibly. Keep it uncommitted for bounded repair.
                match merge_overlapping(&accumulator.text, text, MergeExpectation::LexicalOverlap) {
                    Ok(merged) => accumulator.text = merged,
                    Err(_) => {
                        accumulator.unresolved_from = Some(canonical_duration(frontier));
                        break;
                    }
                }
            } else {
                append_with_spacing(&mut accumulator.text, text);
            }
        }
        frontier = frontier.max(absolute_end);
    }

    if accumulator.unresolved_from.is_none() && frontier < guarded_end_sample {
        if range_is_low_energy(
            clip,
            clip_start_sample,
            frontier,
            guarded_end_sample.min(clip_end_sample),
            silence_threshold,
        ) {
            // Silence at the end of a chunk is explicit transcript coverage.
            frontier = guarded_end_sample.min(clip_end_sample);
        } else {
            accumulator.unresolved_from = Some(canonical_duration(frontier));
        }
    }

    if accumulator.unresolved_from.is_none()
        && plan.boundary == BoundaryKind::Forced
        && guarded_end_sample < canonical_sample(plan.stable_end)
    {
        // Coverage through `guarded_end` is owned, but the right-edge repair
        // interval is intentionally still live. Tell the planner to include
        // the retained overlap on its next decode.
        accumulator.unresolved_from = Some(canonical_duration(frontier));
    }

    accumulator.accepted_through = canonical_duration(frontier);
    if let Some(unresolved_from) = accumulator.unresolved_from
        && guarded_end_sample.saturating_sub(canonical_sample(unresolved_from))
            > MAX_ACCURATE_LIVE_REPAIR_SAMPLES
    {
        // Request a bounded independent decode when timestamp alignment has
        // stalled. This marker is handled in the same worker call and must
        // never permanently disable the live transcription planner.
        accumulator.degraded = Some("timestamp_repair_exhausted");
    }
}

fn hypothesis_is_confirmed(
    previous: &AccurateHypothesis,
    current_text: &str,
    current_range: phorminx_app::incremental::TimeRange,
) -> bool {
    const MAX_HYPOTHESIS_WORDS: usize = 256;
    previous.range.start < current_range.end
        && current_range.start < previous.range.end
        && current_range.end
            >= previous
                .range
                .end
                .saturating_add(canonical_duration(ACCURATE_REPAIR_OVERLAP_SAMPLES))
        && longest_word_overlap(&previous.text, current_text, MAX_HYPOTHESIS_WORDS) >= 2
}

fn merge_confirmed_hypothesis(left: &str, right: &str) -> Option<String> {
    const MAX_HYPOTHESIS_WORDS: usize = 256;
    if left.trim().is_empty() {
        return Some(right.trim().to_owned());
    }
    let left_words = normalized_tail_word_ranges(left, MAX_HYPOTHESIS_WORDS);
    let overlaps = matching_word_overlaps(left, right, MAX_HYPOTHESIS_WORDS);
    let overlap = overlaps.last().copied().unwrap_or(0);
    if overlap < 2 || overlap > left_words.len() || overlaps.len() != 1 {
        // Repeated words do not prove which audio occurrence owns the text.
        // Keep the audio uncommitted instead of making duplication permanent.
        return None;
    }
    let replace_from = left_words[left_words.len() - overlap].1.start;
    let mut merged = left[..replace_from].trim_end().to_owned();
    append_with_spacing(&mut merged, right.trim());
    Some(merged)
}

fn reconcile_accurate_repair<E>(
    committed: &str,
    overlapping: &str,
    has_audio_overlap: bool,
    decode_unowned: impl FnOnce() -> Result<String, E>,
) -> Result<String, E> {
    if has_audio_overlap && !overlapping.trim().is_empty() {
        if let Some(merged) = merge_confirmed_hypothesis(committed, overlapping) {
            return Ok(merged);
        }
        let unowned = decode_unowned()?;
        let mut result = committed.to_owned();
        append_with_spacing(&mut result, unowned.trim());
        return Ok(result);
    }
    let mut result = committed.to_owned();
    append_with_spacing(&mut result, overlapping.trim());
    Ok(result)
}

fn longest_word_overlap(left: &str, right: &str, maximum: usize) -> usize {
    matching_word_overlaps(left, right, maximum)
        .last()
        .copied()
        .unwrap_or(0)
}

fn matching_word_overlaps(left: &str, right: &str, maximum: usize) -> Vec<usize> {
    let left = normalized_tail_word_ranges(left, maximum);
    let right = normalized_word_ranges(right);
    let maximum = left.len().min(right.len()).min(maximum);
    (1..=maximum)
        .filter(|&count| {
            left[left.len() - count..]
                .iter()
                .map(|token| &token.0)
                .eq(right[..count].iter().map(|token| &token.0))
        })
        .collect()
}

/// Seam repair only compares a bounded suffix. Re-tokenizing an hours-long
/// transcript on every chunk made the matching work grow with session length.
/// Retain absolute UTF-8 byte ranges so replacement still preserves punctuation.
fn normalized_tail_word_ranges(
    input: &str,
    maximum: usize,
) -> Vec<(String, std::ops::Range<usize>)> {
    if maximum == 0 {
        return Vec::new();
    }
    let mut words = Vec::new();
    let mut end = None;
    for (index, character) in input.char_indices().rev() {
        if character.is_alphanumeric() || character == '_' {
            end.get_or_insert(index + character.len_utf8());
        } else if let Some(word_end) = end.take() {
            let start = index + character.len_utf8();
            words.push((input[start..word_end].to_lowercase(), start..word_end));
            if words.len() == maximum {
                break;
            }
        }
    }
    if words.len() < maximum
        && let Some(word_end) = end
    {
        words.push((input[..word_end].to_lowercase(), 0..word_end));
    }
    words.reverse();
    words
}

fn normalized_word_ranges(input: &str) -> Vec<(String, std::ops::Range<usize>)> {
    let mut words = Vec::new();
    let mut start = None;
    for (index, character) in input.char_indices() {
        if character.is_alphanumeric() || character == '_' {
            start.get_or_insert(index);
        } else if let Some(word_start) = start.take() {
            words.push((input[word_start..index].to_lowercase(), word_start..index));
        }
    }
    if let Some(word_start) = start {
        words.push((input[word_start..].to_lowercase(), word_start..input.len()));
    }
    words
}

fn validated_chunk_hypothesis(
    plan: phorminx_app::incremental::ChunkPlan,
    clip: &AudioClip,
    segments: &[phorminx_whisper::TimedSegment],
    silence_threshold: f32,
    timestamp_jitter_samples: u64,
) -> Option<String> {
    let clip_start = canonical_sample(plan.range.start);
    let clip_end = clip_start.checked_add(clip.samples.len() as u64)?;
    let mut frontier = clip_start;
    let mut text = String::new();
    for segment in segments {
        let start = clip_start.checked_add(canonical_sample(segment.start))?;
        let end = clip_start.checked_add(canonical_sample(segment.end))?;
        if end <= start || start < frontier || end > clip_end {
            return None;
        }
        if start > frontier
            && start.saturating_sub(frontier) > timestamp_jitter_samples
            && !range_is_low_energy(clip, clip_start, frontier, start, silence_threshold)
        {
            return None;
        }
        let segment_text = strip_known_non_speech_annotations(&segment.text);
        let segment_text = segment_text.trim();
        let body_is_silence = range_is_low_energy(clip, clip_start, start, end, silence_threshold);
        if segment_text.is_empty() {
            if !body_is_silence {
                return None;
            }
        } else if !body_is_silence {
            append_with_spacing(&mut text, segment_text);
        }
        frontier = end;
    }
    if frontier < clip_end
        && !range_is_low_energy(clip, clip_start, frontier, clip_end, silence_threshold)
    {
        return None;
    }
    (!text.trim().is_empty()).then_some(text)
}

fn range_is_low_energy(
    clip: &AudioClip,
    clip_start_sample: u64,
    absolute_start: u64,
    absolute_end: u64,
    silence_threshold: f32,
) -> bool {
    if absolute_end <= absolute_start {
        return true;
    }
    if absolute_start < clip_start_sample {
        return false;
    }
    let local_start = absolute_start.saturating_sub(clip_start_sample) as usize;
    let local_end = absolute_end.saturating_sub(clip_start_sample) as usize;
    let Some(samples) = clip
        .samples
        .get(local_start..local_end.min(clip.samples.len()))
    else {
        return false;
    };
    if samples.len() != local_end.saturating_sub(local_start) || samples.is_empty() {
        return false;
    }
    let mean_square = samples
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum::<f64>()
        / samples.len() as f64;
    mean_square.sqrt() <= f64::from(silence_threshold.max(0.000_1))
}

fn append_with_spacing(output: &mut String, value: &str) {
    if value.is_empty() {
        return;
    }
    if !output.is_empty()
        && !output.ends_with(char::is_whitespace)
        && !value.starts_with(|character: char| {
            character.is_whitespace() || ".,!?;:".contains(character)
        })
    {
        output.push(' ');
    }
    output.push_str(value);
}

/// Flags repeated phrases for diagnostics without retaining or logging content.
/// Text alone cannot distinguish intentional repetition from a decoder loop;
/// this must never reject a transcript or trigger a replacement transcription.
fn has_pathological_repetition(text: &str) -> bool {
    const MIN_SPAN_WORDS: usize = 5;
    const REPEATS: usize = 4;
    const MAX_SPAN_WORDS: usize = 48;

    let words = text
        .split_whitespace()
        .map(|word| {
            word.trim_matches(|character: char| !character.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let maximum_span = (words.len() / REPEATS).min(MAX_SPAN_WORDS);
    for span in MIN_SPAN_WORDS..=maximum_span {
        let repeated_width = span * REPEATS;
        for start in 0..=words.len().saturating_sub(repeated_width) {
            let candidate = &words[start..start + span];
            if (1..REPEATS).all(|repeat| {
                let offset = start + repeat * span;
                words[offset..offset + span] == *candidate
            }) {
                return true;
            }
        }
    }
    false
}

fn transcribe_extended_accurate<R>(
    recognizer: &R,
    incremental: Option<PartialAccumulator>,
    audio: &mut ExtendedCapturedAudio,
    stats: FinalAudioStats,
    language: &str,
    id: DictationId,
) -> Result<Transcript, String>
where
    R: SpeechRecognizer,
{
    let retained_from = audio.retained_from();
    transcribe_extended_accurate_with_source(
        recognizer,
        incremental,
        stats,
        retained_from,
        language,
        id,
        |range| {
            let span = audio.snapshot(range).map_err(|error| error.to_string())?;
            audio_span_to_clip(span).map_err(|error| error.to_string())
        },
    )
}

fn transcribe_extended_accurate_with_source<R>(
    recognizer: &R,
    incremental: Option<PartialAccumulator>,
    stats: FinalAudioStats,
    retained_from: u64,
    language: &str,
    id: DictationId,
    mut snapshot: impl FnMut(SampleRange) -> Result<AudioClip, String>,
) -> Result<Transcript, String>
where
    R: SpeechRecognizer,
{
    let full_duration = Duration::from_secs_f64(stats.total_samples as f64 / 16_000.0);
    if let Some(accumulator) = incremental {
        let tail_attempt = (|| {
            let plan = final_tail_plan(&accumulator, full_duration).map_err(str::to_owned)?;
            let start_sample = (plan.start.as_secs_f64() * 16_000.0).floor() as u64;
            if start_sample < retained_from {
                return Err("extended Accurate final tail precedes retained audio".to_owned());
            }
            if start_sample >= stats.total_samples {
                return Err("extended Accurate capture has an empty final tail".to_owned());
            }
            let tail = snapshot(
                SampleRange::new(start_sample, stats.total_samples)
                    .map_err(|error| error.to_string())?,
            )
            .map_err(|error| format!("extended Accurate final tail is not recoverable: {error}"))?;
            let options = TranscriptionOptions {
                language: Some(language),
                thread_count: None,
                audio_context: None,
            };
            let (recognition, tail_compute_time) =
                WallComputeClock.measure(|| recognizer.transcribe(&tail, &options));
            let mut tail_transcript = recognition.map_err(|error| error.to_string())?;
            tail_transcript.inference_time = tail_compute_time;
            suppress_non_speech_annotation(&mut tail_transcript);
            let original_tail = tail_transcript.clone();
            let assembled = assemble_retained_incremental_transcript(
                &accumulator,
                tail_transcript,
                tail.rms(),
                full_duration,
            );
            let transcript = match assembled {
                Ok(transcript) => transcript,
                Err("tail_overlap_unresolved") if accumulator.timestamp_stable => {
                    let owned = canonical_sample(accumulator.accepted_through);
                    let offset = owned
                        .checked_sub(start_sample)
                        .and_then(|offset| usize::try_from(offset).ok())
                        .filter(|offset| *offset <= tail.samples.len())
                        .ok_or_else(|| {
                            "extended Accurate ownership is outside retained audio".to_owned()
                        })?;
                    let unowned = AudioClip {
                        samples: tail.samples[offset..].to_vec(),
                        sample_rate: tail.sample_rate,
                    };
                    let mut recovered = Transcript {
                        text: accumulator.text.clone(),
                        backend: "whisper.cpp",
                        model_load_time: accumulator.model_load_time,
                        inference_time: accumulator
                            .partial_compute_time
                            .saturating_add(tail_compute_time),
                        audio_duration: full_duration,
                    };
                    // Recognition already found words in this tail. A quiet
                    // unowned suffix is not evidence of silence: using a
                    // second energy gate here can delete those words merely
                    // because the louder overlap belongs to the prefix.
                    if !unowned.samples.is_empty() {
                        let (decoded, elapsed) =
                            WallComputeClock.measure(|| recognizer.transcribe(&unowned, &options));
                        recovered.inference_time = recovered.inference_time.saturating_add(elapsed);
                        match decoded {
                            Ok(mut decoded) => {
                                suppress_non_speech_annotation(&mut decoded);
                                if decoded.text.trim().is_empty() {
                                    append_with_spacing(
                                        &mut recovered.text,
                                        original_tail.text.trim(),
                                    );
                                    eprintln!(
                                        "dictation_id={} event=accurate_tail_retry_empty recovery=preserve_text",
                                        id.0
                                    );
                                } else {
                                    append_with_spacing(&mut recovered.text, decoded.text.trim());
                                }
                                recovered.backend = decoded.backend;
                                recovered.model_load_time =
                                    recovered.model_load_time.max(decoded.model_load_time);
                            }
                            Err(_) => {
                                // A failed optional repair must not turn an
                                // otherwise deliverable dictation into an error.
                                append_with_spacing(&mut recovered.text, original_tail.text.trim());
                                eprintln!(
                                    "dictation_id={} event=accurate_tail_retry_failed recovery=preserve_text",
                                    id.0
                                );
                            }
                        }
                    }
                    recovered
                }
                Err(reason) => {
                    return Err(format!(
                        "extended Accurate seam could not be proven: {reason}"
                    ));
                }
            };
            eprintln!(
                "dictation_id={} state=Transcribing event=extended_final_tail tail_audio_ms={}",
                id.0,
                tail.duration().as_millis()
            );
            Ok(transcript)
        })();
        match tail_attempt {
            Ok(transcript) => return Ok(transcript),
            Err(error) if retained_from != 0 => {
                return Err(format!(
                    "extended Accurate retained-tail recovery failed: {error}"
                ));
            }
            Err(_) => {}
        }
    }

    if retained_from != 0 {
        return Err(
            "extended Accurate committed text is unavailable for retained audio".to_owned(),
        );
    }

    eprintln!(
        "dictation_id={} state=Transcribing event=accurate_recovery path=bounded_spool",
        id.0
    );
    transcribe_accurate_sequential(recognizer, stats, language, full_duration, &mut snapshot)
}

fn transcribe_accurate_sequential<R>(
    recognizer: &R,
    stats: FinalAudioStats,
    language: &str,
    full_duration: Duration,
    snapshot: &mut impl FnMut(SampleRange) -> Result<AudioClip, String>,
) -> Result<Transcript, String>
where
    R: SpeechRecognizer,
{
    const WINDOW: u64 = 16_000 * 30;
    const OVERLAP: u64 = 16_000 * 2;
    let options = TranscriptionOptions {
        language: Some(language),
        thread_count: None,
        audio_context: None,
    };
    let mut output = String::new();
    let mut cursor = 0_u64;
    let mut inference_time = Duration::ZERO;
    let mut model_load_time = Duration::ZERO;
    let mut backend = None;
    let mut previous_was_silence = true;
    while cursor < stats.total_samples {
        let end = stats.total_samples.min(cursor.saturating_add(WINDOW));
        let clip = snapshot(SampleRange::new(cursor, end).map_err(|error| error.to_string())?)?;
        let (recognized, compute) =
            WallComputeClock.measure(|| recognizer.transcribe(&clip, &options));
        let mut recognized = recognized.map_err(|error| error.to_string())?;
        inference_time = inference_time.saturating_add(compute);
        model_load_time = model_load_time.max(recognized.model_load_time);
        backend.get_or_insert(recognized.backend);
        suppress_non_speech_annotation(&mut recognized);
        let text = recognized.text.trim();
        if text.is_empty() {
            if clip.rms() > 0.001 {
                return Err("extended Accurate recovery found uncertain empty speech".to_owned());
            }
            previous_was_silence = true;
        } else if output.is_empty() {
            output.push_str(text);
            previous_was_silence = false;
        } else {
            output = merge_overlapping(
                &output,
                text,
                if previous_was_silence {
                    MergeExpectation::Silence
                } else {
                    MergeExpectation::LexicalOverlap
                },
            )
            .map_err(|_| "extended Accurate recovery could not prove a window seam".to_owned())?;
            previous_was_silence = false;
        }
        if end == stats.total_samples {
            break;
        }
        cursor = end.saturating_sub(OVERLAP);
    }
    Ok(Transcript {
        text: output,
        backend: backend.unwrap_or("whisper.cpp"),
        model_load_time,
        inference_time,
        audio_duration: full_duration,
    })
}

fn transcribe_final<R>(
    recognizer: &R,
    incremental: Option<PartialAccumulator>,
    full_clip: &AudioClip,
    language: &str,
    full_audio_context: u32,
    id: DictationId,
) -> Result<Transcript, String>
where
    R: SpeechRecognizer,
{
    transcribe_final_with_clock(
        recognizer,
        incremental,
        full_clip,
        language,
        full_audio_context,
        id,
        &WallComputeClock,
    )
}

fn transcribe_final_with_clock<R, C>(
    recognizer: &R,
    incremental: Option<PartialAccumulator>,
    full_clip: &AudioClip,
    language: &str,
    _full_audio_context: u32,
    id: DictationId,
    clock: &C,
) -> Result<Transcript, String>
where
    R: SpeechRecognizer,
    C: ComputeClock,
{
    let mut fallback = None;
    let mut partial_compute_time = Duration::ZERO;
    if let Some(accumulator) = incremental {
        partial_compute_time = accumulator.partial_compute_time;
        match transcribe_final_tail(recognizer, &accumulator, full_clip, language, clock) {
            Ok(transcript) => {
                let tail_compute_time = transcript
                    .inference_time
                    .saturating_sub(accumulator.partial_compute_time);
                eprintln!(
                    "dictation_id={} state=Transcribing event=incremental_final_tail stable_ms={} tail_audio_ms={} partial_compute_ms={} tail_compute_ms={}",
                    id.0,
                    accumulator.stable_end.as_millis(),
                    full_clip
                        .duration()
                        .saturating_sub(
                            final_tail_plan(&accumulator, full_clip.duration())
                                .map_or(accumulator.stable_end, |plan| plan.start),
                        )
                        .as_millis(),
                    accumulator.partial_compute_time.as_millis(),
                    tail_compute_time.as_millis()
                );
                return Ok(transcript);
            }
            Err(error) => fallback = Some(error),
        }
    }

    let options = TranscriptionOptions {
        language: Some(language),
        thread_count: None,
        // Accurate production recognition uses the model's native encoder
        // context. Reduced audio_ctx remains benchmark-only.
        audio_context: None,
    };
    let (recognition, fallback_compute_time) =
        clock.measure(|| recognizer.transcribe(full_clip, &options));
    let mut transcript = recognition.map_err(|error| error.to_string())?;
    let doomed_tail_compute_time = fallback
        .as_ref()
        .map_or(Duration::ZERO, |error| error.compute_time);
    transcript.inference_time = partial_compute_time
        .saturating_add(doomed_tail_compute_time)
        .saturating_add(fallback_compute_time);
    suppress_non_speech_annotation(&mut transcript);
    if let Some(error) = fallback {
        eprintln!(
            "dictation_id={} state=Transcribing event=incremental_fallback reason={} partial_compute_ms={} doomed_tail_compute_ms={} fallback_compute_ms={}",
            id.0,
            error.reason,
            partial_compute_time.as_millis(),
            error.compute_time.as_millis(),
            fallback_compute_time.as_millis()
        );
    }
    Ok(transcript)
}

fn transcribe_final_tail<R, C>(
    recognizer: &R,
    accumulator: &PartialAccumulator,
    full_clip: &AudioClip,
    language: &str,
    clock: &C,
) -> Result<Transcript, TailAttemptError>
where
    R: SpeechRecognizer,
    C: ComputeClock,
{
    // Eligibility must be established before copying audio or invoking
    // Whisper. An invalid partial session goes directly to the one full-clip
    // fallback in `transcribe_final`.
    let plan = final_tail_plan(accumulator, full_clip.duration())
        .map_err(TailAttemptError::before_recognition)?;
    let tail_start = plan.start;
    let start_sample =
        (tail_start.as_secs_f64() * f64::from(full_clip.sample_rate)).floor() as usize;
    if start_sample >= full_clip.samples.len() {
        return Err(TailAttemptError::before_recognition("empty_final_tail"));
    }
    let tail = AudioClip::new(
        full_clip.samples[start_sample..].to_vec(),
        full_clip.sample_rate,
    )
    .map_err(|_| TailAttemptError::before_recognition("invalid_final_tail"))?;
    let options = TranscriptionOptions {
        language: Some(language),
        thread_count: None,
        audio_context: None,
    };
    let (recognition, tail_compute_time) = clock.measure(|| recognizer.transcribe(&tail, &options));
    let mut tail_transcript = recognition.map_err(|_| TailAttemptError {
        reason: "tail_recognition_failed",
        compute_time: tail_compute_time,
    })?;
    tail_transcript.inference_time = tail_compute_time;
    suppress_non_speech_annotation(&mut tail_transcript);
    assemble_incremental_transcript(
        accumulator,
        tail_transcript,
        tail.rms(),
        full_clip.duration(),
    )
    .map_err(|reason| TailAttemptError {
        reason,
        compute_time: tail_compute_time,
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct TailAttemptError {
    reason: &'static str,
    compute_time: Duration,
}

impl TailAttemptError {
    fn before_recognition(reason: &'static str) -> Self {
        Self {
            reason,
            compute_time: Duration::ZERO,
        }
    }
}

trait ComputeClock {
    fn measure<T>(&self, operation: impl FnOnce() -> T) -> (T, Duration);
}

struct WallComputeClock;

impl ComputeClock for WallComputeClock {
    fn measure<T>(&self, operation: impl FnOnce() -> T) -> (T, Duration) {
        let started = Instant::now();
        let result = operation();
        (result, started.elapsed())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FinalTailPlan {
    start: Duration,
    expectation: MergeExpectation,
}

fn final_tail_plan(
    accumulator: &PartialAccumulator,
    full_audio_duration: Duration,
) -> Result<FinalTailPlan, &'static str> {
    if accumulator.next_sequence == 0 || accumulator.text.trim().is_empty() {
        return Err(accumulator.degraded.unwrap_or("no_stable_partial"));
    }
    if accumulator.stable_end > full_audio_duration {
        return Err("stable_audio_exceeds_final");
    }
    if accumulator.timestamp_stable {
        let accepted = canonical_sample(
            accumulator
                .unresolved_from
                .unwrap_or(accumulator.accepted_through),
        );
        return Ok(FinalTailPlan {
            // Re-decode the overlap deliberately retained by capture. This is
            // bounded regardless of total dictation length and gives Whisper
            // enough left context to repair the release seam.
            start: canonical_duration(accepted.saturating_sub(ACCURATE_REPAIR_OVERLAP_SAMPLES)),
            expectation: MergeExpectation::LexicalOverlap,
        });
    }
    if let Some(reason) = accumulator.degraded {
        return Err(reason);
    }
    let boundary = accumulator.last_boundary.ok_or("missing_boundary")?;
    Ok(FinalTailPlan {
        start: accumulator.stable_end.saturating_sub(CHUNK_OVERLAP),
        expectation: MergeExpectation::from(boundary),
    })
}

fn assemble_incremental_transcript(
    accumulator: &PartialAccumulator,
    tail_transcript: Transcript,
    tail_rms: f32,
    full_audio_duration: Duration,
) -> Result<Transcript, &'static str> {
    assemble_incremental_transcript_with_policy(
        accumulator,
        tail_transcript,
        tail_rms,
        full_audio_duration,
        false,
    )
}

fn assemble_retained_incremental_transcript(
    accumulator: &PartialAccumulator,
    tail_transcript: Transcript,
    tail_rms: f32,
    full_audio_duration: Duration,
) -> Result<Transcript, &'static str> {
    assemble_incremental_transcript_with_policy(
        accumulator,
        tail_transcript,
        tail_rms,
        full_audio_duration,
        true,
    )
}

fn assemble_incremental_transcript_with_policy(
    accumulator: &PartialAccumulator,
    tail_transcript: Transcript,
    tail_rms: f32,
    full_audio_duration: Duration,
    preserve_committed_on_ambiguous_seam: bool,
) -> Result<Transcript, &'static str> {
    let plan = final_tail_plan(accumulator, full_audio_duration)?;
    if tail_transcript.text.trim().is_empty() && tail_rms > 0.001 {
        return Err("uncertain_empty_tail");
    }
    if tail_rms <= 0.001 {
        if tail_transcript.text.trim().is_empty() {
            return Ok(Transcript {
                text: accumulator.text.clone(),
                backend: tail_transcript.backend,
                model_load_time: accumulator
                    .model_load_time
                    .max(tail_transcript.model_load_time),
                inference_time: accumulator
                    .partial_compute_time
                    .saturating_add(tail_transcript.inference_time),
                audio_duration: full_audio_duration,
            });
        }
        if merge_overlapping(
            &accumulator.text,
            &tail_transcript.text,
            MergeExpectation::LexicalOverlap,
        )
        .is_err()
            && (!preserve_committed_on_ambiguous_seam || tail_rms == 0.0)
        {
            // Only a zero-energy retained tail proves silence. Quiet or
            // sparse speech can have low whole-window RMS; let its recognized
            // words reach ownership repair instead of discarding them. Legacy
            // full-audio sessions can still retry their low-energy ambiguity.
            if !preserve_committed_on_ambiguous_seam {
                return Err("low_energy_unmatched_tail");
            }
            return Ok(Transcript {
                text: accumulator.text.clone(),
                backend: tail_transcript.backend,
                model_load_time: accumulator
                    .model_load_time
                    .max(tail_transcript.model_load_time),
                inference_time: accumulator
                    .partial_compute_time
                    .saturating_add(tail_transcript.inference_time),
                audio_duration: full_audio_duration,
            });
        }
    }
    let text = match merge_overlapping(&accumulator.text, &tail_transcript.text, plan.expectation) {
        Ok(text) => text,
        Err(_) if preserve_committed_on_ambiguous_seam && !accumulator.timestamp_stable => {
            // An ambiguous lexical seam is not grounds to reject committed
            // text. Conservatively preserve both sides; possible duplication
            // is preferable to deleting dictated speech.
            let mut preserved = accumulator.text.clone();
            append_with_spacing(&mut preserved, tail_transcript.text.trim());
            preserved
        }
        Err(_) => return Err("tail_overlap_unresolved"),
    };

    Ok(Transcript {
        text,
        backend: tail_transcript.backend,
        model_load_time: accumulator
            .model_load_time
            .max(tail_transcript.model_load_time),
        inference_time: accumulator
            .partial_compute_time
            .saturating_add(tail_transcript.inference_time),
        audio_duration: full_audio_duration,
    })
}

fn suppress_non_speech_annotation(transcript: &mut Transcript) {
    transcript.text = strip_known_non_speech_annotations(&transcript.text);
}

struct DictationContext {
    app_executable: Option<String>,
    language: String,
    formatting: WorkerFormatting,
    runtime_formatting: RuntimeFormatting,
    insertion_preference: InsertionPreference,
    verified_variant: Option<AccurateModelVariant>,
    activation_block: Option<ActivationBlockReason>,
    /// A launcher voice note: the text goes to this investigation and nothing
    /// is typed into the focused application.
    investigation: Option<i64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActivationBlockReason {
    ProfileDenied,
    InstantLanguageMismatch,
}

impl ActivationBlockReason {
    fn label(self) -> &'static str {
        match self {
            Self::ProfileDenied => "profile_denied",
            Self::InstantLanguageMismatch => "instant_language_mismatch",
        }
    }

    fn message(self) -> &'static str {
        match self {
            Self::ProfileDenied => "Dictation is disabled by this application profile.",
            Self::InstantLanguageMismatch => {
                "This application profile requests a language that does not match the resident Instant model. Change the profile language or use Accurate mode."
            }
        }
    }
}

impl DictationContext {
    fn global(settings: &Settings, verified_variant: Option<AccurateModelVariant>) -> Result<Self> {
        if verified_variant
            .is_some_and(|variant| !variant.supports_language(&settings.recognition.language))
        {
            return Err(anyhow!(
                "the verified English-only Whisper model cannot transcribe the configured language"
            ));
        }
        Ok(Self {
            app_executable: None,
            language: settings.recognition.language.clone(),
            formatting: WorkerFormatting::from_settings(settings)?,
            runtime_formatting: RuntimeFormatting::try_from(settings.formatting.strength)?,
            insertion_preference: InsertionPreference::Automatic,
            verified_variant,
            activation_block: None,
            investigation: None,
        })
    }

    fn for_target(
        target: Option<TargetSnapshot>,
        persistence: &Persistence,
        settings: &Settings,
        verified_variant: Option<AccurateModelVariant>,
    ) -> Result<Self> {
        let context = Self::global(settings, verified_variant)?;
        let executable = target.and_then(TargetSnapshot::executable_name);
        let mut context = Self::for_executable(context, executable, persistence, settings)?;
        context.resolve_prompts(persistence);
        Ok(context)
    }

    /// Replaces prompt references in custom instructions with each prompt's
    /// latest text, so library edits apply to the next dictation.
    fn resolve_prompts(&mut self, persistence: &Persistence) {
        // Built-in formatting texts may have been edited in Prompts.
        phorminx_app::builtin_prompts::apply_formatting(persistence);
        if let FormatProfile::Custom(instructions) = &self.formatting.profile {
            let resolved = phorminx_app::prompts::resolve_with(persistence, instructions);
            if !resolved.missing.is_empty() {
                eprintln!(
                    "dictation_id=0 state=Idle event=prompt_missing count={}",
                    resolved.missing.len()
                );
            }
            self.formatting.profile = FormatProfile::Custom(resolved.text);
        }
    }

    fn for_executable(
        mut context: Self,
        executable: Option<String>,
        persistence: &Persistence,
        settings: &Settings,
    ) -> Result<Self> {
        let Some(executable) = executable else {
            return Ok(context);
        };
        let identity = ExecutableIdentity::new(executable.clone())
            .context("resolved target executable identity is invalid")?;
        context.app_executable = Some(executable);
        let Some(profile) = persistence
            .app_profiles()
            .get(&identity)
            .context("failed to load the application profile")?
        else {
            return Ok(context);
        };
        if let Some(profile_language) = profile.language {
            if !profile_language_matches_resident_model(
                settings.recognition.mode,
                &settings.recognition.language,
                &profile_language,
            ) {
                context.activation_block = Some(ActivationBlockReason::InstantLanguageMismatch);
            } else {
                context.language = profile_language;
            }
        }
        if context
            .verified_variant
            .is_some_and(|variant| !variant.supports_language(&context.language))
        {
            return Err(anyhow!(
                "the verified English-only Whisper model cannot transcribe the active application profile language"
            ));
        }
        context.insertion_preference = profile.insertion_preference;
        if profile.deny {
            context.activation_block = Some(ActivationBlockReason::ProfileDenied);
        }
        context.runtime_formatting = match profile.formatting_style {
            FormattingStyle::Raw => RuntimeFormatting::Raw,
            FormattingStyle::Light => RuntimeFormatting::Light,
            FormattingStyle::Balanced => RuntimeFormatting::Balanced,
            FormattingStyle::Strong => RuntimeFormatting::Strong,
            FormattingStyle::Structured => RuntimeFormatting::Structured,
            FormattingStyle::Custom => RuntimeFormatting::Custom,
        };
        context.formatting.profile = match profile.formatting_style {
            FormattingStyle::Raw => FormatProfile::Raw,
            FormattingStyle::Light => FormatProfile::Light,
            FormattingStyle::Balanced => FormatProfile::Balanced,
            FormattingStyle::Strong => FormatProfile::Strong,
            FormattingStyle::Structured => FormatProfile::Structured,
            FormattingStyle::Custom => FormatProfile::Custom(
                profile
                    .custom_instructions
                    .context("custom application profile has no instructions")?,
            ),
        };
        Ok(context)
    }
}

fn profile_language_matches_resident_model(
    mode: RecognitionMode,
    resident_language: &str,
    profile_language: &str,
) -> bool {
    mode != RecognitionMode::Instant || profile_language.eq_ignore_ascii_case(resident_language)
}

#[derive(Clone)]
struct WorkerFormatting {
    profile: FormatProfile,
    model: Option<ModelName>,
    model_identity: Option<OllamaModelIdentity>,
    keep_alive: KeepAlive,
    passes: u8,
}

impl WorkerFormatting {
    fn from_settings(settings: &Settings) -> Result<Self> {
        let profile = match settings.formatting.strength {
            FormattingStrength::Raw => FormatProfile::Raw,
            FormattingStrength::Light => FormatProfile::Light,
            FormattingStrength::Balanced => FormatProfile::Balanced,
            FormattingStrength::Strong => FormatProfile::Strong,
            FormattingStrength::Structured => FormatProfile::Structured,
            FormattingStrength::Custom => FormatProfile::Custom(
                settings
                    .formatting
                    .custom_instructions
                    .clone()
                    .context("custom formatting instructions are missing")?,
            ),
        };
        let model = settings
            .formatting
            .ollama_model
            .clone()
            .map(ModelName::parse)
            .transpose()
            .context("invalid selected Ollama model")?;
        let model_identity = settings.formatting.ollama_model_identity.clone();
        if matches!(
            &profile,
            FormatProfile::Balanced
                | FormatProfile::Strong
                | FormatProfile::Structured
                | FormatProfile::Custom(_)
        ) && (model.is_none() || model_identity.is_none())
        {
            return Err(anyhow!(
                "AI formatting requires a verified pinned Ollama model identity"
            ));
        }
        let keep_alive = match settings.formatting.ollama_lifecycle {
            OllamaLifecycle::Instant => KeepAlive::Indefinite,
            OllamaLifecycle::Balanced => KeepAlive::For(Duration::from_secs(15 * 60)),
            OllamaLifecycle::MemorySaver => KeepAlive::UnloadAfterRequest,
        };
        Ok(Self {
            profile,
            model,
            model_identity,
            keep_alive,
            passes: settings.formatting.passes,
        })
    }

    fn uses_ollama(&self) -> bool {
        matches!(
            &self.profile,
            FormatProfile::Balanced
                | FormatProfile::Strong
                | FormatProfile::Structured
                | FormatProfile::Custom(_)
        )
    }
}

struct ProcessedTranscript {
    transcript: Transcript,
    raw_text: String,
    normalized_text: String,
    cleaned_text: Option<String>,
    formatting_time: Duration,
    /// Release receipt through audio finalization and worker dequeue. This is
    /// kept content-free and persisted as part of the STT-stage latency.
    pre_stt_time: Duration,
    warnings: Vec<String>,
    language: String,
    app_executable: Option<String>,
    lifecycle: Option<LifecycleTiming>,
    terminal: TerminalMetadata,
}

#[derive(Clone, Copy, Debug)]
struct LifecycleTiming {
    release: ReleaseTiming,
    worker_started_at: Instant,
    worker_completed_at: Instant,
}

fn process_transcript(
    mut transcript: Transcript,
    language: &str,
    formatting: &WorkerFormatting,
    ollama: Option<&OllamaClient>,
    aliases: &[LexiconEntry],
    app_executable: Option<&str>,
    cancel: &CancellationToken,
) -> ProcessedTranscript {
    let raw_text = transcript.text.clone();
    let normalized_text = apply_aliases(
        &normalize_transcript(&raw_text),
        aliases,
        language,
        app_executable,
    );
    let formatting_started = Instant::now();
    let mut warnings = Vec::new();
    if has_pathological_repetition(&raw_text) {
        warnings.push("recognition_repeated_phrase".to_owned());
    }
    let mut terminal = TerminalMetadata::default();
    let _ollama_compute = formatting
        .uses_ollama()
        .then(|| production_workload_coordinator().try_begin(RuntimeActivityKind::Ollama))
        .transpose()
        .ok()
        .flatten();
    let mut model_formatted = false;
    let (selected, cleaned_text) = match &formatting.profile {
        FormatProfile::Raw => (raw_text.clone(), None),
        FormatProfile::Light => (normalized_text.clone(), None),
        FormatProfile::Balanced
        | FormatProfile::Strong
        | FormatProfile::Structured
        | FormatProfile::Custom(_) => {
            match (
                ollama.filter(|_| _ollama_compute.is_some()),
                formatting.model.as_ref(),
            ) {
                (Some(client), Some(model)) => {
                    if normalized_text.len() > 64 * 1024 {
                        match client.format_document(
                            model,
                            &normalized_text,
                            &formatting.profile,
                            formatting.keep_alive.clone(),
                            cancel,
                        ) {
                            Ok(result) => {
                                terminal.formatting_chunk_count = Some(result.chunks.len() as u64);
                                if result.disposition != DocumentFormatDisposition::Completed {
                                    warnings.push(format!(
                                        "ollama_document:{}",
                                        document_disposition(result.disposition)
                                    ));
                                }
                                model_formatted = result.model.is_some();
                                let cleaned = result.model.as_ref().map(|_| result.text.clone());
                                (result.text, cleaned)
                            }
                            Err(_) => {
                                warnings.push("ollama_fallback:document_rejected".to_owned());
                                (normalized_text.clone(), None)
                            }
                        }
                    } else {
                        let outcome = client.format_passes(
                            model,
                            &normalized_text,
                            &formatting.profile,
                            formatting.keep_alive.clone(),
                            cancel,
                            formatting.passes,
                        );
                        if outcome.requested > 1 {
                            warnings.push(passes_warning(outcome.completed, outcome.requested));
                        }
                        match (outcome.completed, outcome.failure) {
                            (0, Some(reason)) => {
                                warnings
                                    .push(format!("ollama_fallback:{}", fallback_label(&reason)));
                                (normalized_text.clone(), None)
                            }
                            _ => {
                                model_formatted = outcome.completed > 0;
                                (outcome.text.clone(), Some(outcome.text))
                            }
                        }
                    }
                }
                _ => {
                    warnings.push("ollama_fallback:model_identity_unverified".to_owned());
                    (normalized_text.clone(), None)
                }
            }
        }
    };
    terminal.formatting_style = applied_formatting(&formatting.profile, model_formatted);
    let formatting_time = formatting_started.elapsed();
    transcript.text = selected;
    ProcessedTranscript {
        transcript,
        raw_text,
        normalized_text,
        cleaned_text,
        formatting_time,
        pre_stt_time: Duration::ZERO,
        warnings,
        language: language.to_owned(),
        app_executable: app_executable.map(str::to_owned),
        lifecycle: None,
        terminal,
    }
}

/// The style that produced the selected output, as History shows it: `None`
/// when the speech was kept as heard, or when the model did not format it.
fn applied_formatting(profile: &FormatProfile, model_formatted: bool) -> Option<FormattingStyle> {
    match profile {
        FormatProfile::Raw => None,
        FormatProfile::Light => Some(FormattingStyle::Light),
        FormatProfile::Balanced => model_formatted.then_some(FormattingStyle::Balanced),
        FormatProfile::Strong => model_formatted.then_some(FormattingStyle::Strong),
        FormatProfile::Structured => model_formatted.then_some(FormattingStyle::Structured),
        FormatProfile::Custom(_) => model_formatted.then_some(FormattingStyle::Custom),
    }
}

fn installed_ollama_identity_matches(
    client: &OllamaClient,
    model: &ModelName,
    expected: &OllamaModelIdentity,
    cancel: &CancellationToken,
) -> bool {
    client
        .discover(cancel)
        .ok()
        .and_then(|catalog| {
            catalog
                .select(&SelectionPolicy::Exact(model.clone()))
                .ok()
                .cloned()
        })
        .is_some_and(|installed| expected.matches(installed.digest.as_deref(), installed.size))
}

fn document_disposition(disposition: DocumentFormatDisposition) -> &'static str {
    match disposition {
        DocumentFormatDisposition::Completed => "completed",
        DocumentFormatDisposition::PartiallyFormatted => "partially_formatted",
        DocumentFormatDisposition::RawBypass => "raw_bypass",
        DocumentFormatDisposition::Cancelled => "cancelled",
        DocumentFormatDisposition::ServiceLost => "service_lost",
        DocumentFormatDisposition::SourceFallbackOutputLimit => "output_limit",
    }
}

/// Words the user taught Phorminx, as a Whisper hint so they are recognized
/// correctly in the first place instead of only being replaced afterwards.
fn lexicon_vocabulary_hint(aliases: &[LexiconEntry]) -> Option<String> {
    phorminx_whisper::vocabulary_hint(
        aliases
            .iter()
            .filter(|alias| alias.entry.enabled)
            .map(|alias| alias.entry.canonical.as_str()),
    )
}

fn apply_aliases(
    input: &str,
    aliases: &[LexiconEntry],
    language: &str,
    app_executable: Option<&str>,
) -> String {
    let mut applicable = aliases
        .iter()
        .filter(|entry| {
            entry.entry.enabled
                && entry.entry.app_executable.as_deref().is_none_or(|scope| {
                    app_executable.is_some_and(|app| scope.eq_ignore_ascii_case(app))
                })
                && entry
                    .entry
                    .language
                    .as_deref()
                    .is_none_or(|scope| scope.eq_ignore_ascii_case(language))
        })
        .collect::<Vec<_>>();
    applicable.sort_by_key(|entry| std::cmp::Reverse(entry.entry.alias.len()));

    let mut output = input.to_owned();
    for entry in applicable {
        let replacement = match entry.entry.case_policy {
            CasePolicy::PreserveInput | CasePolicy::UseCanonical => entry.entry.canonical.clone(),
            CasePolicy::Lowercase => entry.entry.canonical.to_lowercase(),
            CasePolicy::Uppercase => entry.entry.canonical.to_uppercase(),
        };
        output = replace_bounded(&output, &entry.entry.alias, &replacement);
    }
    output
}

fn replace_bounded(input: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return input.to_owned();
    }
    let mut output = String::with_capacity(input.len());
    let mut cursor = 0;
    while let Some(relative) = input[cursor..].find(needle) {
        let start = cursor + relative;
        let end = start + needle.len();
        let left_is_word = input[..start]
            .chars()
            .next_back()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
        let right_is_word = input[end..]
            .chars()
            .next()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
        let needle_starts_word = needle
            .chars()
            .next()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
        let needle_ends_word = needle
            .chars()
            .next_back()
            .is_some_and(|character| character.is_alphanumeric() || character == '_');
        if (needle_starts_word && left_is_word) || (needle_ends_word && right_is_word) {
            output.push_str(&input[cursor..end]);
        } else {
            output.push_str(&input[cursor..start]);
            output.push_str(replacement);
        }
        cursor = end;
    }
    output.push_str(&input[cursor..]);
    output
}

fn persist_transcript(
    persistence: &Persistence,
    processed: &ProcessedTranscript,
    insertion_started_at: Instant,
    insertion_completed_at: Instant,
) -> phorminx_persistence::Result<bool> {
    let lifecycle = processed.lifecycle;
    let draft = DictationDraft {
        created_at_ms: now_ms(),
        raw_text: processed.raw_text.clone(),
        normalized_text: Some(processed.normalized_text.clone()),
        cleaned_text: processed.cleaned_text.clone(),
        selected_output: processed.transcript.text.clone(),
        language: Some(processed.language.clone()),
        target_executable: processed.app_executable.clone(),
        timings: TimingMetadata {
            audio_duration_ms: Some(
                processed
                    .transcript
                    .audio_duration
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            ),
            stt_duration_ms: Some(
                processed
                    .pre_stt_time
                    .saturating_add(processed.transcript.inference_time)
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            ),
            formatting_duration_ms: Some(
                processed
                    .formatting_time
                    .as_millis()
                    .min(u128::from(u64::MAX)) as u64,
            ),
            insertion_duration_ms: Some(duration_ms(
                insertion_completed_at.saturating_duration_since(insertion_started_at),
            )),
            audio_finalization_duration_ms: lifecycle
                .map(|timing| duration_ms(timing.release.audio_finalization_time())),
            worker_queue_duration_ms: lifecycle.map(|timing| {
                duration_ms(
                    timing
                        .worker_started_at
                        .saturating_duration_since(timing.release.audio_finalized_at),
                )
            }),
            release_to_insert_duration_ms: lifecycle.map(|timing| {
                duration_ms(
                    insertion_completed_at.saturating_duration_since(timing.release.released_at),
                )
            }),
        },
        warnings: processed.warnings.clone(),
    };
    persistence
        .history()
        .insert_with_terminal_metadata(&draft, &processed.terminal)
        .map(|inserted| inserted.is_some())
}

fn duration_ms(duration: Duration) -> u64 {
    duration.as_millis().min(u128::from(u64::MAX)) as u64
}

fn retention_policy(retention: HistoryRetention) -> RetentionPolicy {
    match retention {
        HistoryRetention::Disabled => RetentionPolicy::Disabled,
        HistoryRetention::OneDay => RetentionPolicy::Hours24,
        HistoryRetention::SevenDays => RetentionPolicy::Days7,
        HistoryRetention::ThirtyDays => RetentionPolicy::Days30,
        HistoryRetention::Indefinite => RetentionPolicy::Indefinite,
    }
}

/// Generation is not streamed, so response headers arrive only after the
/// whole answer, and a cold model load (about ten seconds for a 7B model)
/// comes first. The old five-second limit made most restructuring requests
/// time out and fall back to unformatted text. Cancellation is observed while
/// waiting, so a long limit does not delay Quit.
fn formatting_ollama_client() -> OllamaClient {
    OllamaClient::new(
        OllamaEndpoint::default(),
        ClientTimeouts {
            connect: Duration::from_secs(1),
            response_headers: Duration::from_secs(45),
            response_body: Duration::from_secs(10),
            overall: Duration::from_secs(60),
        },
    )
    .expect("the fixed formatting Ollama timeout policy is valid")
}

/// Short limits for discovery and identity probes, which never generate.
fn production_ollama_client() -> OllamaClient {
    OllamaClient::new(
        OllamaEndpoint::default(),
        ClientTimeouts {
            connect: Duration::from_secs(1),
            response_headers: Duration::from_secs(4),
            response_body: Duration::from_secs(2),
            overall: Duration::from_secs(5),
        },
    )
    .expect("the fixed production Ollama timeout policy is valid")
}

fn install_verified_vosk_assets(
    settings_store: &SettingsStore,
) -> Result<Option<(PathBuf, PathBuf)>> {
    use std::io::Write;
    use std::os::windows::process::CommandExt;

    let Some(runtime_archive) = choose_zip_archive("Choose official Vosk runtime ZIP") else {
        return Ok(None);
    };
    let Some(model_archive) = choose_zip_archive("Choose official English Vosk model ZIP") else {
        return Ok(None);
    };
    let destination = settings_store
        .path()
        .parent()
        .context("settings directory is unavailable")?
        .join(format!("vosk-assets-{}", now_ms()));
    let script_path = std::env::temp_dir().join(format!(
        "phorminx-verified-vosk-import-{}-{}.ps1",
        std::process::id(),
        now_ms()
    ));
    let mut script = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&script_path)
        .context("could not create the verified importer")?;
    script
        .write_all(include_bytes!(
            "../../../scripts/Install-PhorminxVoskAssets.ps1"
        ))
        .and_then(|_| script.flush())
        .and_then(|_| script.sync_all())
        .context("could not stage the verified importer")?;
    drop(script);
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let status = Command::new("powershell.exe")
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script_path)
        .arg("-RuntimeArchive")
        .arg(&runtime_archive)
        .arg("-ModelArchive")
        .arg(&model_archive)
        .arg("-DestinationRoot")
        .arg(&destination)
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = std::fs::remove_file(&script_path);
    if !status.is_ok_and(|status| status.success()) {
        return Err(anyhow!(
            "archive verification or safe extraction was rejected"
        ));
    }
    let runtime_path = destination.join("runtime/vosk");
    let model_path = destination.join("models/vosk-model-small-en-us-0.15");
    if !phorminx_vosk::inspect(&runtime_path, &model_path, "en").is_ready() {
        return Err(anyhow!(
            "installed assets failed the native readiness probe"
        ));
    }
    Ok(Some((runtime_path, model_path)))
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

fn elapsed_since_release(released_at: Instant, stage_at: Instant) -> Duration {
    stage_at.saturating_duration_since(released_at)
}

#[cfg(test)]
mod composition_tests {
    #[test]
    fn launcher_always_toggles_independently_of_legacy_direct_hold_setting() {
        use super::*;
        for mode in [RecordingMode::Hold, RecordingMode::Toggle] {
            assert!(activation_stops_recording(
                true,
                mode,
                RuntimeState::Listening
            ));
            assert!(!activation_stops_recording(true, mode, RuntimeState::Idle));
            assert!(!activation_stops_recording(
                true,
                mode,
                RuntimeState::Transcribing
            ));
            assert!(!release_stops_recording(true, mode));
        }
        assert!(release_stops_recording(false, RecordingMode::Hold));
        assert!(!activation_stops_recording(
            false,
            RecordingMode::Hold,
            RuntimeState::Listening
        ));
        assert!(!release_stops_recording(false, RecordingMode::Toggle));
        assert!(activation_stops_recording(
            false,
            RecordingMode::Toggle,
            RuntimeState::Listening
        ));
    }

    #[test]
    fn launcher_respects_explicit_appearance_preferences() {
        use super::*;
        use phorminx_app::settings::AppearancePreference;
        let mut settings = Settings::default();
        settings.appearance.theme = AppearancePreference::Dark;
        assert_eq!(
            launcher_overlay_status(&settings),
            OverlayStatus::LauncherDark
        );
        settings.appearance.theme = AppearancePreference::Light;
        assert_eq!(
            launcher_overlay_status(&settings),
            OverlayStatus::LauncherLight
        );
    }
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    use super::*;
    use phorminx_persistence::NewLexiconEntry;

    fn alias(id: i64, spoken: &str, written: &str, language: Option<&str>) -> LexiconEntry {
        LexiconEntry {
            id,
            entry: NewLexiconEntry {
                canonical: written.to_owned(),
                alias: spoken.to_owned(),
                language: language.map(str::to_owned),
                app_executable: None,
                case_policy: CasePolicy::UseCanonical,
                enabled: true,
            },
        }
    }

    fn partial(text: &str, boundary: BoundaryKind) -> PartialAccumulator {
        PartialAccumulator {
            text: text.to_owned(),
            stable_end: Duration::from_secs(8),
            accepted_through: Duration::ZERO,
            unresolved_from: None,
            timestamp_stable: false,
            last_boundary: Some(boundary),
            next_sequence: 1,
            partial_compute_time: Duration::from_millis(400),
            model_load_time: Duration::from_millis(100),
            degraded: None,
            provisional: None,
        }
    }

    fn transcript(text: &str) -> Transcript {
        Transcript {
            text: text.to_owned(),
            backend: "fake",
            model_load_time: Duration::from_millis(100),
            inference_time: Duration::from_millis(200),
            audio_duration: Duration::from_secs(3),
        }
    }

    fn append_test_segments(
        accumulator: &mut PartialAccumulator,
        plan: phorminx_app::incremental::ChunkPlan,
        segments: &[phorminx_whisper::TimedSegment],
        sample: f32,
    ) {
        let samples = canonical_sample(plan.range.duration()) as usize;
        let clip = AudioClip::new(vec![sample; samples], WHISPER_SAMPLE_RATE).unwrap();
        append_timestamp_stable_segments(accumulator, plan, &clip, segments, 0.003);
    }

    fn append_test_segments_with_samples(
        accumulator: &mut PartialAccumulator,
        plan: phorminx_app::incremental::ChunkPlan,
        segments: &[phorminx_whisper::TimedSegment],
        samples: Vec<f32>,
    ) {
        assert_eq!(
            samples.len(),
            canonical_sample(plan.range.duration()) as usize
        );
        let clip = AudioClip::new(samples, WHISPER_SAMPLE_RATE).unwrap();
        append_timestamp_stable_segments(accumulator, plan, &clip, segments, 0.003);
    }

    #[test]
    fn cleanup_failure_overrides_success_before_formatting_or_insertion() {
        let result = require_audio_cleanup::<u8>(Ok(7), Err("injected permission loss".to_owned()));
        assert_eq!(
            result.unwrap_err(),
            "encrypted audio scratch cleanup failed: injected permission loss"
        );
    }

    #[test]
    fn cleanup_is_still_reported_when_recognition_also_fails() {
        let result = require_audio_cleanup::<u8>(
            Err("decoder failed".to_owned()),
            Err("injected permission loss".to_owned()),
        );
        let error = result.unwrap_err();
        assert!(error.contains("transcription failed (decoder failed)"));
        assert!(error.contains("cleanup also failed (injected permission loss)"));
    }

    #[test]
    fn recognition_failure_survives_successful_cleanup() {
        assert_eq!(
            require_audio_cleanup::<u8>(Err("decoder failed".to_owned()), Ok(())).unwrap_err(),
            "decoder failed"
        );
    }

    #[test]
    fn every_active_capture_integrity_fault_has_a_content_free_safe_stop_reason() {
        for (fault, expected) in [
            (ExtendedCaptureFault::CallbackOverflow, "capture_overflow"),
            (ExtendedCaptureFault::StreamFailed, "device_loss"),
            (ExtendedCaptureFault::Resampling, "resampling"),
            (ExtendedCaptureFault::SpoolQuota, "scratch_quota"),
            (ExtendedCaptureFault::SpoolIntegrity, "scratch_integrity"),
            (ExtendedCaptureFault::SpoolIo, "scratch_io"),
            (ExtendedCaptureFault::WorkerUnavailable, "capture_worker"),
            (ExtendedCaptureFault::WorkerPanicked, "capture_worker"),
            (
                ExtendedCaptureFault::SampleAccountingOverflow,
                "sample_accounting",
            ),
            (
                ExtendedCaptureFault::UncommittedAudioBacklog,
                "recognition_backlog",
            ),
        ] {
            assert_eq!(auto_stop_reason(fault).unwrap().label(), expected);
        }
        assert!(capture_fault_has_recoverable_audio(
            ExtendedCaptureFault::UncommittedAudioBacklog
        ));
        for fatal in [
            ExtendedCaptureFault::CallbackOverflow,
            ExtendedCaptureFault::StreamFailed,
            ExtendedCaptureFault::Resampling,
            ExtendedCaptureFault::SpoolQuota,
            ExtendedCaptureFault::SpoolIntegrity,
            ExtendedCaptureFault::SpoolIo,
            ExtendedCaptureFault::WorkerUnavailable,
            ExtendedCaptureFault::WorkerPanicked,
            ExtendedCaptureFault::SampleAccountingOverflow,
        ] {
            assert!(!capture_fault_has_recoverable_audio(fatal));
        }
        for non_active in [
            ExtendedCaptureFault::InvalidConfiguration,
            ExtendedCaptureFault::InvalidSnapshot,
            ExtendedCaptureFault::FinalizerBusy,
        ] {
            assert_eq!(auto_stop_reason(non_active), None);
        }
    }

    #[test]
    fn timestamp_stability_discards_overlap_without_lexical_guessing() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let first = ChunkPlan {
            id: DictationId(1),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            first,
            &[TimedSegment {
                text: "Alpha beta.".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            }],
            0.1,
        );
        let second = ChunkPlan {
            id: DictationId(1),
            sequence: 1,
            range: TimeRange {
                start: Duration::from_millis(2_500),
                end: Duration::from_secs(5),
            },
            stable_end: Duration::from_secs(5),
            start_overlap: Some(MergeExpectation::Silence),
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            second,
            &[
                TimedSegment {
                    text: "beta.".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_millis(400),
                },
                TimedSegment {
                    text: "Gamma.".to_owned(),
                    start: Duration::from_millis(500),
                    end: Duration::from_millis(2_500),
                },
            ],
            0.1,
        );

        assert_eq!(accumulator.text, "Alpha beta. Gamma.");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(5));
    }

    #[test]
    fn repetition_diagnostic_flags_long_phrases_but_not_short_emphasis() {
        assert!(has_pathological_repetition(
            "the same decoder phrase repeats forever the same decoder phrase repeats forever the same decoder phrase repeats forever the same decoder phrase repeats forever"
        ));
        assert!(!has_pathological_repetition("very very very important"));
        assert!(!has_pathological_repetition(
            "red green blue red green blue red green blue"
        ));
        assert!(!has_pathological_repetition(
            "the same phrase again, and then one ordinary conclusion"
        ));
    }

    #[test]
    fn release_priority_aborts_only_the_obsolete_partial() {
        let registry = CancellationRegistry::default();
        let abort = registry.begin_partial(DictationId(7));
        assert!(!abort.load(Ordering::Acquire));
        registry.prioritize_final(DictationId(7));
        assert!(abort.load(Ordering::Acquire));
        assert!(!registry.is_cancelled(DictationId(7)));
        registry.end_partial(DictationId(7));
    }

    #[test]
    fn release_priority_tombstone_aborts_a_partial_that_has_not_started_yet() {
        let registry = CancellationRegistry::default();
        let id = DictationId(8);

        // FIFO order: release is published while an older partial command is
        // queued, before that command calls begin_partial.
        registry.prioritize_final(id);
        let obsolete = registry.begin_partial(id);
        assert!(obsolete.load(Ordering::Acquire));
        registry.end_partial(id);

        // Only dequeuing the final command clears the tombstone. A new
        // dictation using this id would not inherit the release priority.
        registry.begin_final(id);
        let later = registry.begin_partial(id);
        assert!(!later.load(Ordering::Acquire));
    }

    #[test]
    fn release_latency_includes_work_before_worker_dequeue() {
        let released_at = Instant::now();
        let worker_dequeued_at = released_at + Duration::from_millis(37);
        let inserted_at = released_at + Duration::from_millis(91);

        assert_eq!(
            elapsed_since_release(released_at, worker_dequeued_at),
            Duration::from_millis(37)
        );
        assert_eq!(
            elapsed_since_release(released_at, inserted_at),
            Duration::from_millis(91)
        );
    }

    #[test]
    fn forced_boundary_is_repaired_by_the_next_overlapping_decode() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let first = ChunkPlan {
            id: DictationId(9),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Forced,
        };
        append_test_segments(
            &mut accumulator,
            first,
            &[
                TimedSegment {
                    text: "well accepted".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_millis(800),
                },
                TimedSegment {
                    text: "guarded".to_owned(),
                    start: Duration::from_millis(800),
                    end: Duration::from_secs(3),
                },
            ],
            0.1,
        );
        assert_eq!(accumulator.text, "well accepted");
        assert_eq!(accumulator.accepted_through, Duration::from_millis(800));
        assert_eq!(
            accumulator.unresolved_from,
            Some(Duration::from_millis(800))
        );

        let later = ChunkPlan {
            id: DictationId(9),
            sequence: 1,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(5),
            },
            stable_end: Duration::from_secs(5),
            start_overlap: Some(MergeExpectation::LexicalOverlap),
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            later,
            &[TimedSegment {
                text: "well accepted guarded and repaired".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(5),
            }],
            0.1,
        );
        accumulator.timestamp_stable = true;
        accumulator.stable_end = Duration::from_secs(5);
        accumulator.last_boundary = Some(BoundaryKind::Silence);
        accumulator.next_sequence = 2;

        assert_eq!(accumulator.text, "well accepted guarded and repaired");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(5));
        assert_eq!(accumulator.unresolved_from, None);
        assert_eq!(
            final_tail_plan(&accumulator, Duration::from_secs(6))
                .unwrap()
                .start,
            Duration::from_secs(3)
        );
    }

    #[test]
    fn first_segment_gap_never_advances_the_canonical_frontier() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let plan = ChunkPlan {
            id: DictationId(12),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            plan,
            &[TimedSegment {
                text: "late speech".to_owned(),
                start: Duration::from_secs(1),
                end: Duration::from_secs(2),
            }],
            0.1,
        );
        assert!(accumulator.text.is_empty());
        assert_eq!(accumulator.accepted_through, Duration::ZERO);
        assert_eq!(accumulator.unresolved_from, Some(Duration::ZERO));
    }

    #[test]
    fn stripped_empty_segment_over_energy_is_never_acknowledged() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(120),
                sequence: 0,
                range: TimeRange {
                    start: Duration::ZERO,
                    end: Duration::from_secs(3),
                },
                stable_end: Duration::from_secs(3),
                start_overlap: None,
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "[BLANK_AUDIO]".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            }],
            0.1,
        );

        assert!(accumulator.text.is_empty());
        assert_eq!(accumulator.accepted_through, Duration::ZERO);
        assert_eq!(accumulator.unresolved_from, Some(Duration::ZERO));
    }

    #[test]
    fn hallucinated_segment_over_silence_is_ignored_but_silence_is_covered() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(121),
                sequence: 0,
                range: TimeRange {
                    start: Duration::ZERO,
                    end: Duration::from_secs(3),
                },
                stable_end: Duration::from_secs(3),
                start_overlap: None,
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "invented words".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            }],
            0.0,
        );

        assert!(accumulator.text.is_empty());
        assert_eq!(accumulator.accepted_through, Duration::from_secs(3));
        assert_eq!(accumulator.unresolved_from, None);
    }

    #[test]
    fn internal_timestamp_gap_preserves_only_the_contiguous_prefix() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let plan = ChunkPlan {
            id: DictationId(13),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            plan,
            &[
                TimedSegment {
                    text: "proven".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                },
                TimedSegment {
                    text: "after gap".to_owned(),
                    start: Duration::from_millis(1_500),
                    end: Duration::from_secs(2),
                },
            ],
            0.1,
        );
        assert_eq!(accumulator.text, "proven");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(1));
        assert_eq!(accumulator.unresolved_from, Some(Duration::from_secs(1)));
        accumulator.next_sequence = 1;
        accumulator.last_boundary = Some(BoundaryKind::Silence);
        accumulator.timestamp_stable = true;
        assert_eq!(
            final_tail_plan(&accumulator, Duration::from_secs(4))
                .unwrap()
                .start,
            Duration::ZERO
        );
    }

    #[test]
    fn overlap_only_segments_and_timestamp_regression_cannot_move_frontier() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator {
            text: "accepted prefix".to_owned(),
            accepted_through: Duration::from_secs(2),
            ..PartialAccumulator::default()
        };
        let plan = ChunkPlan {
            id: DictationId(14),
            sequence: 1,
            range: TimeRange {
                start: Duration::from_secs(1),
                end: Duration::from_secs(4),
            },
            stable_end: Duration::from_secs(4),
            start_overlap: Some(MergeExpectation::Silence),
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            plan,
            &[
                TimedSegment {
                    text: "overlap only".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                },
                TimedSegment {
                    text: "straddles frontier".to_owned(),
                    start: Duration::from_millis(500),
                    end: Duration::from_millis(1_500),
                },
            ],
            0.1,
        );
        assert_eq!(accumulator.text, "accepted prefix");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(2));
        assert_eq!(accumulator.unresolved_from, Some(Duration::from_secs(2)));
    }

    #[test]
    fn unprovable_straddling_segment_retains_audio_instead_of_duplicating_text() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator {
            text: "accepted".to_owned(),
            accepted_through: Duration::from_secs(2),
            ..PartialAccumulator::default()
        };
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(10),
                sequence: 1,
                range: TimeRange {
                    start: Duration::from_millis(1_800),
                    end: Duration::from_secs(4),
                },
                stable_end: Duration::from_secs(4),
                start_overlap: Some(MergeExpectation::Silence),
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "changed boundary".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_millis(700),
            }],
            0.1,
        );
        assert_eq!(accumulator.text, "accepted");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(2));
        assert_eq!(accumulator.unresolved_from, Some(Duration::from_secs(2)));
    }

    #[test]
    fn low_energy_pause_is_explicit_coverage_and_does_not_freeze_progress() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let plan = ChunkPlan {
            id: DictationId(20),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Silence,
        };
        let mut samples = vec![0.1; 16_000 * 3];
        samples[16_000..32_000].fill(0.0);
        append_test_segments_with_samples(
            &mut accumulator,
            plan,
            &[
                TimedSegment {
                    text: "before".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                },
                TimedSegment {
                    text: "after".to_owned(),
                    start: Duration::from_secs(2),
                    end: Duration::from_secs(3),
                },
            ],
            samples,
        );

        assert_eq!(accumulator.text, "before after");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(3));
        assert_eq!(accumulator.unresolved_from, None);
    }

    #[test]
    fn sub_frame_timestamp_drift_does_not_create_a_permanent_gap() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        let plan = ChunkPlan {
            id: DictationId(21),
            sequence: 0,
            range: TimeRange {
                start: Duration::ZERO,
                end: Duration::from_secs(3),
            },
            stable_end: Duration::from_secs(3),
            start_overlap: None,
            boundary: BoundaryKind::Silence,
        };
        append_test_segments(
            &mut accumulator,
            plan,
            &[
                TimedSegment {
                    text: "one".to_owned(),
                    start: Duration::ZERO,
                    end: Duration::from_secs(1),
                },
                TimedSegment {
                    text: "two".to_owned(),
                    start: Duration::from_millis(1_040),
                    end: Duration::from_secs(3),
                },
            ],
            0.1,
        );

        assert_eq!(accumulator.text, "one two");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(3));
        assert_eq!(accumulator.unresolved_from, None);
    }

    #[test]
    fn energetic_timestamp_gap_is_retried_and_later_repaired_from_audio() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(22),
                sequence: 0,
                range: TimeRange {
                    start: Duration::ZERO,
                    end: Duration::from_secs(3),
                },
                stable_end: Duration::from_secs(3),
                start_overlap: None,
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "late".to_owned(),
                start: Duration::from_secs(1),
                end: Duration::from_secs(2),
            }],
            0.1,
        );
        assert_eq!(accumulator.unresolved_from, Some(Duration::ZERO));

        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(22),
                sequence: 1,
                range: TimeRange {
                    start: Duration::ZERO,
                    end: Duration::from_secs(6),
                },
                stable_end: Duration::from_secs(6),
                start_overlap: Some(MergeExpectation::LexicalOverlap),
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "late and repaired".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(6),
            }],
            0.1,
        );

        assert_eq!(accumulator.text, "late and repaired");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(6));
        assert_eq!(accumulator.unresolved_from, None);
    }

    #[test]
    fn persistent_timestamp_uncertainty_never_grows_live_repair_without_bound() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator::default();
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(25),
                sequence: 0,
                range: TimeRange {
                    start: Duration::ZERO,
                    end: Duration::from_secs(15),
                },
                stable_end: Duration::from_secs(15),
                start_overlap: None,
                boundary: BoundaryKind::Forced,
            },
            &[TimedSegment {
                text: "late".to_owned(),
                start: Duration::from_secs(1),
                end: Duration::from_secs(2),
            }],
            0.1,
        );

        assert_eq!(accumulator.accepted_through, Duration::ZERO);
        assert_eq!(accumulator.unresolved_from, Some(Duration::ZERO));
        assert_eq!(accumulator.degraded, Some("timestamp_repair_exhausted"));
    }

    #[test]
    fn repeated_phrase_at_a_straddling_seam_is_preserved_without_stalling() {
        use phorminx_app::incremental::{ChunkPlan, TimeRange};
        use phorminx_whisper::TimedSegment;

        let mut accumulator = PartialAccumulator {
            text: "go go".to_owned(),
            accepted_through: Duration::from_secs(2),
            ..PartialAccumulator::default()
        };
        append_test_segments(
            &mut accumulator,
            ChunkPlan {
                id: DictationId(23),
                sequence: 1,
                range: TimeRange {
                    start: Duration::from_secs(1),
                    end: Duration::from_secs(3),
                },
                stable_end: Duration::from_secs(3),
                start_overlap: Some(MergeExpectation::LexicalOverlap),
                boundary: BoundaryKind::Silence,
            },
            &[TimedSegment {
                text: "go go now".to_owned(),
                start: Duration::ZERO,
                end: Duration::from_secs(2),
            }],
            0.1,
        );

        assert_eq!(accumulator.text, "go go now");
        assert_eq!(accumulator.accepted_through, Duration::from_secs(3));
        assert_eq!(accumulator.unresolved_from, None);
    }

    #[test]
    fn three_hour_continuous_accurate_session_advances_with_constant_audio_state() {
        use phorminx_app::incremental::IncrementalPlanner;
        use phorminx_whisper::TimedSegment;

        let id = DictationId(24);
        let mut planner = IncrementalPlanner::default();
        planner.start(id);
        let mut accumulator = PartialAccumulator::default();
        let mut maximum_decode_samples = 0_usize;
        for sequence in 0..3_600_u32 {
            let captured = Duration::from_secs(u64::from(sequence + 1) * 3);
            assert!(planner.needs_probe(id, captured));
            let plan = planner.observe(id, captured, false).unwrap();
            assert_eq!(plan.sequence, sequence);
            let clip_samples = canonical_sample(plan.range.duration()) as usize;
            maximum_decode_samples = maximum_decode_samples.max(clip_samples);
            let clip = AudioClip::new(vec![0.1; clip_samples], 16_000).unwrap();
            let hypothesis = (plan.range.start.as_secs()..plan.range.end.as_secs())
                .map(|second| format!("word{second} alpha{second} beta{second} omega{second}"))
                .collect::<Vec<_>>()
                .join(" ");
            append_timestamp_stable_segments(
                &mut accumulator,
                plan,
                &clip,
                &[TimedSegment {
                    text: hypothesis,
                    start: Duration::ZERO,
                    end: plan.range.duration(),
                }],
                0.003,
            );
            let expected = if sequence == 0 {
                Duration::ZERO
            } else {
                plan.range.end.saturating_sub(Duration::from_secs(3))
            };
            assert_eq!(accumulator.accepted_through, expected);
            assert_eq!(accumulator.unresolved_from, Some(expected));
            let repair_from = accumulator
                .unresolved_from
                .map(|frontier| frontier.saturating_sub(Duration::from_secs(2)));
            planner.partial_completed(id, sequence, true, repair_from);
        }

        assert_eq!(
            accumulator.accepted_through,
            Duration::from_secs(3 * 60 * 60 - 3)
        );
        assert_eq!(
            accumulator
                .provisional
                .as_ref()
                .map(|hypothesis| hypothesis.commit_through),
            Some(Duration::from_secs(3 * 60 * 60))
        );
        // The production worker records this after each successful partial;
        // this fixture drives the lower-level accumulator directly.
        accumulator.next_sequence = 3_600;
        accumulator.timestamp_stable = true;
        accumulator.last_boundary = Some(BoundaryKind::Forced);
        let release_plan = final_tail_plan(&accumulator, Duration::from_secs(3 * 60 * 60)).unwrap();
        assert_eq!(release_plan.start, Duration::from_secs(3 * 60 * 60 - 5));
        assert_eq!(release_plan.expectation, MergeExpectation::LexicalOverlap);
        assert!(
            Duration::from_secs(3 * 60 * 60).saturating_sub(release_plan.start)
                <= Duration::from_secs(7)
        );
        assert!(maximum_decode_samples <= 16_000 * 10);
        assert!(accumulator.text.contains("word0 alpha0 beta0 omega0"));
        assert!(
            accumulator
                .text
                .contains("word10794 alpha10794 beta10794 omega10794")
        );
    }

    struct CountingRecognizer {
        clip_lengths: RefCell<Vec<usize>>,
        output: String,
    }

    impl Default for CountingRecognizer {
        fn default() -> Self {
            Self {
                clip_lengths: RefCell::new(Vec::new()),
                output: "full fallback".to_owned(),
            }
        }
    }

    impl CountingRecognizer {
        fn returning(output: &str) -> Self {
            Self {
                output: output.to_owned(),
                ..Self::default()
            }
        }
    }

    impl SpeechRecognizer for CountingRecognizer {
        type Error = std::io::Error;

        fn load(_model_path: &Path) -> Result<Self, Self::Error> {
            Ok(Self::default())
        }

        fn transcribe(
            &self,
            clip: &AudioClip,
            _options: &TranscriptionOptions<'_>,
        ) -> Result<Transcript, Self::Error> {
            self.clip_lengths.borrow_mut().push(clip.samples.len());
            Ok(Transcript {
                text: self.output.clone(),
                backend: "fake",
                model_load_time: Duration::ZERO,
                inference_time: Duration::from_millis(1),
                audio_duration: clip.duration(),
            })
        }
    }

    enum SequencedOutcome {
        Text(&'static str),
        Failure,
    }

    struct SequencedRecognizer {
        outcomes: RefCell<VecDeque<SequencedOutcome>>,
        clip_lengths: RefCell<Vec<usize>>,
    }

    impl SequencedRecognizer {
        fn new(outcomes: impl IntoIterator<Item = SequencedOutcome>) -> Self {
            Self {
                outcomes: RefCell::new(outcomes.into_iter().collect()),
                clip_lengths: RefCell::new(Vec::new()),
            }
        }
    }

    impl SpeechRecognizer for SequencedRecognizer {
        type Error = std::io::Error;

        fn load(_model_path: &Path) -> Result<Self, Self::Error> {
            Ok(Self::new([]))
        }

        fn transcribe(
            &self,
            clip: &AudioClip,
            _options: &TranscriptionOptions<'_>,
        ) -> Result<Transcript, Self::Error> {
            self.clip_lengths.borrow_mut().push(clip.samples.len());
            match self.outcomes.borrow_mut().pop_front().unwrap() {
                SequencedOutcome::Text(text) => Ok(Transcript {
                    text: text.to_owned(),
                    backend: "fake",
                    model_load_time: Duration::ZERO,
                    inference_time: Duration::from_secs(99),
                    audio_duration: clip.duration(),
                }),
                SequencedOutcome::Failure => Err(std::io::Error::other("fake failure")),
            }
        }
    }

    struct ScriptedClock {
        durations: RefCell<VecDeque<Duration>>,
    }

    impl ScriptedClock {
        fn new(durations: impl IntoIterator<Item = Duration>) -> Self {
            Self {
                durations: RefCell::new(durations.into_iter().collect()),
            }
        }
    }

    impl ComputeClock for ScriptedClock {
        fn measure<T>(&self, operation: impl FnOnce() -> T) -> (T, Duration) {
            let result = operation();
            let duration = self.durations.borrow_mut().pop_front().unwrap();
            (result, duration)
        }
    }

    #[test]
    fn aliases_are_exact_bounded_scoped_and_longest_first() {
        let aliases = [
            alias(1, "open ai", "OpenAI", Some("en")),
            alias(2, "ai", "AI", None),
            alias(3, "não usar", "ERRADO", Some("pt-br")),
        ];

        assert_eq!(
            apply_aliases("open ai uses ai, not said.", &aliases, "en", None),
            "OpenAI uses AI, not said."
        );
        assert_eq!(
            replace_bounded("said ai chair", "ai", "AI"),
            "said AI chair"
        );
    }

    #[test]
    fn bounded_seam_tokenizer_matches_full_tokenizer_for_unicode_and_punctuation() {
        for text in [
            "",
            "alpha",
            "go go go",
            "Olá, não! Café_42 — 東京 🙂",
            "  tiny ... words!! ",
        ] {
            let all = normalized_word_ranges(text);
            for maximum in 0..=10 {
                assert_eq!(
                    normalized_tail_word_ranges(text, maximum),
                    all[all.len().saturating_sub(maximum)..]
                );
            }
        }
    }

    #[test]
    fn ambiguous_repair_decodes_only_unowned_audio_and_preserves_spoken_repetitions() {
        let result = reconcile_accurate_repair("go go", "go go now", true, || {
            Ok::<_, ()>("go now".to_owned())
        })
        .unwrap();
        assert_eq!(result, "go go go now");
        assert_eq!(merge_confirmed_hypothesis("go go", "go go now"), None);
        assert!(
            reconcile_accurate_repair("go go", "go go now", true, || Err::<String, _>(
                "decode failed"
            ))
            .is_err()
        );
    }

    #[test]
    fn repair_uses_proven_overlap_but_does_not_deduplicate_disjoint_audio() {
        let merged = reconcile_accurate_repair(
            "the release is ready",
            "is ready today",
            true,
            || -> Result<String, ()> { panic!("a proven seam needs no retry") },
        )
        .unwrap();
        assert_eq!(merged, "the release is ready today");
        let disjoint = reconcile_accurate_repair(
            "very important",
            "very important",
            false,
            || -> Result<String, ()> { panic!("disjoint audio is not retried") },
        )
        .unwrap();
        assert_eq!(disjoint, "very important very important");
    }

    #[test]
    fn retained_model_identity_does_not_query_service_for_unrelated_preferences() {
        let mut settings = Settings::default();
        settings.formatting.strength = FormattingStrength::Balanced;
        settings.formatting.ollama_model = Some("qwen2.5:1.5b".to_owned());
        settings.formatting.ollama_model_identity =
            Some(OllamaModelIdentity::new("a".repeat(64), 1_000).unwrap());
        let identity = settings.formatting.ollama_model_identity.clone();
        settings.formatting.ollama_lifecycle = OllamaLifecycle::MemorySaver;
        verify_settings_model_selection(&mut settings, || panic!("must not query stopped daemon"))
            .unwrap();
        assert_eq!(settings.formatting.ollama_model_identity, identity);
        settings.formatting.ollama_model_identity = None;
        assert!(
            verify_settings_model_selection(&mut settings, || Err(anyhow!("offline"))).is_err()
        );
        assert!(settings.formatting.ollama_model_identity.is_none());
    }

    #[test]
    fn formatting_settings_map_to_local_profiles_and_lifecycles() {
        let mut settings = Settings::default();
        settings.formatting.strength = FormattingStrength::Strong;
        settings.formatting.ollama_model = Some("qwen2.5:3b".to_owned());
        settings.formatting.ollama_model_identity =
            Some(OllamaModelIdentity::new("a".repeat(64), 1_000).unwrap());
        settings.formatting.ollama_lifecycle = OllamaLifecycle::MemorySaver;

        let worker = WorkerFormatting::from_settings(&settings).unwrap();

        assert_eq!(worker.profile, FormatProfile::Strong);
        assert_eq!(worker.model.unwrap().as_str(), "qwen2.5:3b");
        assert_eq!(worker.keep_alive, KeepAlive::UnloadAfterRequest);
    }

    #[test]
    fn release_formatting_does_not_requery_slow_model_tags() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (paths_tx, paths_rx) = mpsc::channel();
        let server = thread::spawn(move || {
            loop {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = Vec::new();
                let mut buffer = [0_u8; 1024];
                let header_end = loop {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                    if let Some(index) = request.windows(4).position(|part| part == b"\r\n\r\n") {
                        break index + 4;
                    }
                };
                let headers = String::from_utf8_lossy(&request[..header_end]);
                let path = headers
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap()
                    .to_owned();
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                while request.len() - header_end < content_length {
                    let count = stream.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                paths_tx.send(path.clone()).unwrap();
                let body = if path == "/api/tags" {
                    thread::sleep(Duration::from_millis(750));
                    format!(
                        "{{\"models\":[{{\"name\":\"qwen2.5:3b\",\"digest\":\"{}\",\"size\":1000}}]}}",
                        "a".repeat(64)
                    )
                } else {
                    "{\"response\":\"Hello world.\",\"done\":true}".to_owned()
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
                if path == "/api/generate" {
                    break;
                }
            }
        });
        let client = OllamaClient::new(
            OllamaEndpoint::ipv4(port),
            ClientTimeouts {
                connect: Duration::from_secs(1),
                response_headers: Duration::from_secs(2),
                response_body: Duration::from_secs(1),
                overall: Duration::from_secs(3),
            },
        )
        .unwrap();
        let formatting = WorkerFormatting {
            passes: 1,
            profile: FormatProfile::Strong,
            model: Some(ModelName::parse("qwen2.5:3b").unwrap()),
            model_identity: Some(OllamaModelIdentity::new("a".repeat(64), 1_000).unwrap()),
            keep_alive: KeepAlive::UnloadAfterRequest,
        };

        let started = Instant::now();
        let _ = process_transcript(
            transcript("hello world"),
            "en",
            &formatting,
            Some(&client),
            &[],
            None,
            &CancellationToken::new(),
        );

        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(
            paths_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            "/api/generate"
        );
        assert!(paths_rx.try_recv().is_err());
        server.join().unwrap();
    }

    #[test]
    fn schema_five_ai_settings_start_with_deterministic_formatting_until_retrusted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.toml");
        std::fs::write(
            &path,
            "schema_version = 5\n[formatting]\nstrength = 'strong'\nollama_model = 'qwen2.5:3b'\n",
        )
        .unwrap();
        let store = SettingsStore::new(path).unwrap();
        let mut effective = store.load().unwrap();

        prepare_effective_settings(&mut effective).unwrap();

        assert_eq!(effective.formatting.strength, FormattingStrength::Light);
        assert_eq!(
            effective.formatting.ollama_model.as_deref(),
            Some("qwen2.5:3b")
        );
        assert!(WorkerFormatting::from_settings(&effective).is_ok());
        let durable = store.load().unwrap();
        assert_eq!(durable.formatting.strength, FormattingStrength::Strong);
        assert_eq!(durable.formatting.ollama_model_identity, None);
    }

    #[test]
    fn native_download_labels_match_every_manifest_variant_and_size() {
        let labels = accurate_model_download_labels();
        assert_eq!(labels.len(), 6);
        for (index, (variant, name)) in [
            (AccurateModelVariant::TinyEnglish, "Tiny English"),
            (AccurateModelVariant::BaseEnglish, "Base English"),
            (AccurateModelVariant::TinyMultilingual, "Tiny Multilingual"),
            (AccurateModelVariant::BaseMultilingual, "Base Multilingual"),
            (AccurateModelVariant::LargeV3Turbo, "Large Turbo"),
        ]
        .into_iter()
        .enumerate()
        {
            let spec = model_for_variant(variant).unwrap();
            assert!(labels[index].contains(name));
            assert!(
                labels[index]
                    .contains(&format!("{:.1} MiB", spec.bytes as f64 / (1024.0 * 1024.0)))
            );
        }
        assert!(labels[5].contains("Browse"));
    }

    #[test]
    fn final_tail_assembles_once_with_full_audio_timing() {
        let assembled = assemble_incremental_transcript(
            &partial("Please send the release notes", BoundaryKind::Forced),
            transcript("the release notes tomorrow morning."),
            0.1,
            Duration::from_secs(11),
        )
        .unwrap();

        assert_eq!(
            assembled.text,
            "Please send the release notes tomorrow morning."
        );
        assert_eq!(assembled.audio_duration, Duration::from_secs(11));
        assert_eq!(assembled.inference_time, Duration::from_millis(600));
    }

    #[test]
    fn final_tail_fails_closed_for_missing_overlap_and_degraded_partial() {
        assert_eq!(
            assemble_incremental_transcript(
                &partial("alpha beta", BoundaryKind::Forced),
                transcript("gamma delta"),
                0.1,
                Duration::from_secs(10),
            )
            .unwrap_err(),
            "tail_overlap_unresolved"
        );
        let mut degraded = partial("alpha beta", BoundaryKind::Silence);
        degraded.degraded = Some("partial_recognition_failed");
        assert_eq!(
            assemble_incremental_transcript(
                &degraded,
                transcript("gamma delta"),
                0.1,
                Duration::from_secs(10),
            )
            .unwrap_err(),
            "partial_recognition_failed"
        );
    }

    #[test]
    fn rejected_tail_compute_is_included_in_full_fallback_total() {
        let recognizer = SequencedRecognizer::new([
            SequencedOutcome::Text("gamma delta"),
            SequencedOutcome::Text("full recovered transcript"),
        ]);
        let clock = ScriptedClock::new([Duration::from_millis(200), Duration::from_millis(300)]);
        let full_clip = AudioClip::new(vec![0.1; 160_000], 16_000).unwrap();

        let result = transcribe_final_with_clock(
            &recognizer,
            Some(partial("alpha beta", BoundaryKind::Forced)),
            &full_clip,
            "en",
            recommended_audio_context(full_clip.duration()),
            DictationId(79),
            &clock,
        )
        .unwrap();

        assert_eq!(result.text, "full recovered transcript");
        assert_eq!(result.inference_time, Duration::from_millis(900));
        let lengths = recognizer.clip_lengths.borrow();
        assert_eq!(lengths.len(), 2);
        assert!(lengths[0] < full_clip.samples.len());
        assert_eq!(lengths[1], full_clip.samples.len());
    }

    #[test]
    fn incremental_repeated_speech_is_delivered_without_retranscription() {
        let repeated = "please keep all of these words please keep all of these words please keep all of these words please keep all of these words";
        let recognizer = SequencedRecognizer::new([SequencedOutcome::Text(repeated)]);
        let clock = ScriptedClock::new([Duration::from_millis(200)]);
        let full_clip = AudioClip::new(vec![0.1; 160_000], 16_000).unwrap();

        let result = transcribe_final_with_clock(
            &recognizer,
            Some(partial("stable introduction", BoundaryKind::Silence)),
            &full_clip,
            "en",
            recommended_audio_context(full_clip.duration()),
            DictationId(81),
            &clock,
        )
        .unwrap();

        assert_eq!(result.text, format!("stable introduction {repeated}"));
        assert_eq!(recognizer.clip_lengths.borrow().len(), 1);
        assert_repeated_speech_delivery(result);
    }

    #[test]
    fn full_accurate_repeated_speech_reaches_normal_delivery() {
        let repeated = "please keep all of these words please keep all of these words please keep all of these words please keep all of these words";
        let recognizer = SequencedRecognizer::new([SequencedOutcome::Text(repeated)]);
        let clock = ScriptedClock::new([Duration::from_millis(200)]);
        let full_clip = AudioClip::new(vec![0.1; 160_000], 16_000).unwrap();
        let result = transcribe_final_with_clock(
            &recognizer,
            None,
            &full_clip,
            "en",
            recommended_audio_context(full_clip.duration()),
            DictationId(82),
            &clock,
        )
        .unwrap();
        assert_eq!(result.text, repeated);
        assert_repeated_speech_delivery(result);
    }

    #[test]
    fn vosk_repeated_speech_reaches_normal_delivery() {
        let mut recognized = transcript(
            "please keep all of these words please keep all of these words please keep all of these words please keep all of these words",
        );
        recognized.backend = "vosk";
        assert_repeated_speech_delivery(recognized);
    }

    fn assert_repeated_speech_delivery(recognized: Transcript) {
        let original = recognized.text.clone();
        for profile in [
            FormatProfile::Raw,
            FormatProfile::Light,
            FormatProfile::Balanced,
        ] {
            let processed = process_transcript(
                recognized.clone(),
                "en",
                &WorkerFormatting {
                    passes: 1,
                    profile: profile.clone(),
                    model: None,
                    model_identity: None,
                    keep_alive: KeepAlive::UnloadAfterRequest,
                },
                None,
                &[],
                None,
                &CancellationToken::new(),
            );
            assert_eq!(processed.raw_text, original);
            let expected = if matches!(profile, FormatProfile::Raw) {
                original.clone()
            } else {
                normalize_transcript(&original)
            };
            assert_eq!(processed.transcript.text, expected);
            assert!(
                processed
                    .warnings
                    .iter()
                    .any(|warning| warning == "recognition_repeated_phrase")
            );
        }
    }

    #[test]
    fn failed_tail_recognition_compute_is_also_included_in_fallback_total() {
        let recognizer = SequencedRecognizer::new([
            SequencedOutcome::Failure,
            SequencedOutcome::Text("full recovered transcript"),
        ]);
        let clock = ScriptedClock::new([Duration::from_millis(200), Duration::from_millis(300)]);
        let full_clip = AudioClip::new(vec![0.1; 160_000], 16_000).unwrap();

        let result = transcribe_final_with_clock(
            &recognizer,
            Some(partial("alpha beta", BoundaryKind::Forced)),
            &full_clip,
            "en",
            recommended_audio_context(full_clip.duration()),
            DictationId(80),
            &clock,
        )
        .unwrap();

        assert_eq!(result.inference_time, Duration::from_millis(900));
        assert_eq!(recognizer.clip_lengths.borrow().len(), 2);
    }

    #[test]
    fn ineligible_partial_sessions_skip_tail_recognition_and_run_one_full_fallback() {
        let mut degraded = partial("stable words", BoundaryKind::Forced);
        degraded.degraded = Some("empty_partial");
        let mut empty = partial("", BoundaryKind::Forced);
        empty.next_sequence = 1;
        let mut missing_boundary = partial("stable words", BoundaryKind::Forced);
        missing_boundary.last_boundary = None;
        let full_clip = AudioClip::new(vec![0.1; 160_000], 16_000).unwrap();

        for accumulator in [degraded, empty, missing_boundary] {
            let recognizer = CountingRecognizer::default();
            let result = transcribe_final(
                &recognizer,
                Some(accumulator),
                &full_clip,
                "en",
                recommended_audio_context(full_clip.duration()),
                DictationId(77),
            )
            .unwrap();

            assert_eq!(result.text, "full fallback");
            assert_eq!(
                recognizer.clip_lengths.borrow().as_slice(),
                [full_clip.samples.len()]
            );
        }
    }

    #[test]
    fn final_tail_plan_rejects_invalid_state_before_audio_work() {
        let mut degraded = partial("stable words", BoundaryKind::Forced);
        degraded.degraded = Some("partial_recognition_failed");
        assert_eq!(
            final_tail_plan(&degraded, Duration::from_secs(10)),
            Err("partial_recognition_failed")
        );

        let mut empty = partial("", BoundaryKind::Forced);
        empty.next_sequence = 1;
        assert_eq!(
            final_tail_plan(&empty, Duration::from_secs(10)),
            Err("no_stable_partial")
        );

        let mut missing_boundary = partial("stable words", BoundaryKind::Forced);
        missing_boundary.last_boundary = None;
        assert_eq!(
            final_tail_plan(&missing_boundary, Duration::from_secs(10)),
            Err("missing_boundary")
        );
    }

    #[test]
    fn silence_tail_can_append_but_uncertain_empty_speech_falls_back() {
        let accumulator = partial("First sentence.", BoundaryKind::Silence);
        let appended = assemble_incremental_transcript(
            &accumulator,
            transcript("Second sentence."),
            0.1,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(appended.text, "First sentence. Second sentence.");

        assert_eq!(
            assemble_incremental_transcript(
                &accumulator,
                transcript(""),
                0.1,
                Duration::from_secs(10),
            )
            .unwrap_err(),
            "uncertain_empty_tail"
        );
        assert_eq!(
            assemble_incremental_transcript(
                &accumulator,
                transcript(""),
                0.000_1,
                Duration::from_secs(10),
            )
            .unwrap()
            .text,
            "First sentence."
        );
    }

    #[test]
    fn known_non_speech_markers_never_reach_final_output() {
        let recognizer = CountingRecognizer::returning("hello [BLANK_AUDIO]");
        let full_clip = AudioClip::new(vec![0.1; 16_000], 16_000).unwrap();
        let result = transcribe_final(
            &recognizer,
            None,
            &full_clip,
            "en",
            recommended_audio_context(full_clip.duration()),
            DictationId(78),
        )
        .unwrap();
        assert_eq!(result.text, "hello");

        let accumulator = partial("Hello.", BoundaryKind::Silence);
        let mut marker_tail = transcript(" [ blank_audio ] ");
        suppress_non_speech_annotation(&mut marker_tail);
        assert_eq!(
            assemble_incremental_transcript(
                &accumulator,
                marker_tail,
                0.0,
                Duration::from_secs(10),
            )
            .unwrap()
            .text,
            "Hello."
        );
    }

    #[test]
    fn low_energy_unmatched_tail_falls_back_instead_of_appending_hallucination() {
        assert_eq!(
            assemble_incremental_transcript(
                &partial("Hello.", BoundaryKind::Silence),
                transcript("invented words"),
                0.000_1,
                Duration::from_secs(10),
            )
            .unwrap_err(),
            "low_energy_unmatched_tail"
        );
    }

    #[test]
    fn zero_energy_retained_tail_does_not_append_unmatched_hallucination() {
        for tail_text in ["", "invented words"] {
            assert_eq!(
                assemble_retained_incremental_transcript(
                    &partial("Hello.", BoundaryKind::Silence),
                    transcript(tail_text),
                    0.0,
                    Duration::from_secs(10),
                )
                .unwrap()
                .text,
                "Hello."
            );
        }
    }

    #[test]
    fn cancellation_is_visible_before_queued_final_or_partial_work_starts() {
        let cancellations = CancellationRegistry::default();
        let shutting_down = AtomicBool::new(false);
        let active = DictationId(80);
        let cancelled = DictationId(81);

        cancellations.cancel(cancelled);
        assert!(!worker_job_cancelled(
            &cancellations,
            &shutting_down,
            active
        ));
        // These checks model a partial and final already ahead of the FIFO
        // Cancel command: both see shared cancellation and skip inference.
        assert!(worker_job_cancelled(
            &cancellations,
            &shutting_down,
            cancelled
        ));
        assert!(worker_job_cancelled(
            &cancellations,
            &shutting_down,
            cancelled
        ));
        cancellations.acknowledge(cancelled);
        assert!(!worker_job_cancelled(
            &cancellations,
            &shutting_down,
            cancelled
        ));
    }

    #[test]
    fn shutdown_flag_skips_every_queued_job_before_fifo_shutdown_arrives() {
        let cancellations = CancellationRegistry::default();
        let shutting_down = AtomicBool::new(true);

        for id in [DictationId(90), DictationId(91), DictationId(92)] {
            assert!(worker_job_cancelled(&cancellations, &shutting_down, id));
        }
    }

    #[test]
    fn cancellation_observed_after_recognition_blocks_followup_formatting() {
        let cancellations = CancellationRegistry::default();
        let shutting_down = AtomicBool::new(false);
        let id = DictationId(93);

        assert!(!worker_job_cancelled(&cancellations, &shutting_down, id));
        // Models the cancellation becoming visible while the non-preemptible
        // recognizer is running and the post-recognition guard seeing it.
        cancellations.cancel(id);
        assert!(worker_job_cancelled(&cancellations, &shutting_down, id));
    }

    #[test]
    fn cancellation_registry_propagates_to_active_ollama_token() {
        let cancellations = CancellationRegistry::default();
        let id = DictationId(94);
        let token = cancellations.begin_formatting(id);
        assert!(!token.is_cancelled());

        cancellations.cancel(id);
        assert!(token.is_cancelled());
        cancellations.end_formatting(id);

        let already_cancelled = cancellations.begin_formatting(id);
        assert!(already_cancelled.is_cancelled());
    }

    #[test]
    fn every_history_retention_maps_without_weakening_policy() {
        assert_eq!(
            retention_policy(HistoryRetention::Disabled),
            RetentionPolicy::Disabled
        );
        assert_eq!(
            retention_policy(HistoryRetention::OneDay),
            RetentionPolicy::Hours24
        );
        assert_eq!(
            retention_policy(HistoryRetention::SevenDays),
            RetentionPolicy::Days7
        );
        assert_eq!(
            retention_policy(HistoryRetention::ThirtyDays),
            RetentionPolicy::Days30
        );
        assert_eq!(
            retention_policy(HistoryRetention::Indefinite),
            RetentionPolicy::Indefinite
        );
    }

    #[test]
    fn fatal_startup_message_is_content_free() {
        assert!(!FATAL_STARTUP_MESSAGE.contains('\\'));
        assert!(!FATAL_STARTUP_MESSAGE.contains('/'));
        assert!(!FATAL_STARTUP_MESSAGE.contains("error="));
        assert!(!FATAL_STARTUP_MESSAGE.contains("model"));
        assert!(!FATAL_STARTUP_MESSAGE.contains("transcript"));
    }

    #[test]
    fn callback_boundary_tail_maps_native_frames_to_the_archival_clip() {
        assert_eq!(tail_start_at_clip_rate(48_000, 48_000, 16_000), 16_000);
        assert_eq!(tail_start_at_clip_rate(47_999, 48_000, 16_000), 15_999);
        assert_eq!(tail_start_at_clip_rate(16_000, 16_000, 16_000), 16_000);
    }

    #[test]
    fn extended_accurate_without_checkpoints_fails_closed_when_spool_read_fails() {
        let recognizer = CountingRecognizer::returning("unused");
        let reads = Cell::new(0_u32);
        let result = transcribe_extended_accurate_with_source(
            &recognizer,
            None,
            FinalAudioStats {
                total_samples: 16_000 * 130,
                peak_retained_samples: 16_000 * 120,
                auto_stopped: false,
            },
            0,
            "en",
            DictationId(90),
            |_| {
                reads.set(reads.get() + 1);
                Err("must not read".to_owned())
            },
        );
        assert!(result.unwrap_err().contains("must not read"));
        assert_eq!(reads.get(), 1);
        assert!(recognizer.clip_lengths.borrow().is_empty());
    }

    #[test]
    fn extended_accurate_without_checkpoints_recovers_in_bounded_overlapping_windows() {
        let recognizer = SequencedRecognizer::new([
            SequencedOutcome::Text("zero one shared two"),
            SequencedOutcome::Text("shared two three four"),
            SequencedOutcome::Text("three four five six"),
            SequencedOutcome::Text("five six seven eight"),
            SequencedOutcome::Text("seven eight nine"),
        ]);
        let requested = RefCell::new(Vec::new());
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            None,
            FinalAudioStats {
                total_samples: 16_000 * 130,
                peak_retained_samples: 16_000 * 120,
                auto_stopped: false,
            },
            0,
            "en",
            DictationId(92),
            |range| {
                requested.borrow_mut().push(range);
                AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();
        let ranges = requested.borrow();
        assert_eq!(ranges.len(), 5);
        assert!(ranges.iter().all(|range| range.len() <= 16_000 * 30));
        assert!(
            ranges
                .windows(2)
                .all(|pair| pair[0].end() - pair[1].start() == 16_000 * 2)
        );
        assert_eq!(
            transcript.text,
            "zero one shared two three four five six seven eight nine"
        );
        assert_eq!(transcript.backend, "fake");
        assert_eq!(transcript.audio_duration, Duration::from_secs(130));
    }

    #[test]
    fn extended_accurate_repeated_speech_reaches_delivery_from_both_final_paths() {
        const REPEATED: &str = "please keep all of these words please keep all of these words please keep all of these words please keep all of these words";
        for retained in [false, true] {
            let recognizer = if retained {
                // The first overlapping decode has no provable lexical seam.
                // Retry only the unowned 120..130s interval, whose words must
                // be appended without deleting intentional earlier repeats.
                SequencedRecognizer::new([
                    SequencedOutcome::Text("closing words"),
                    SequencedOutcome::Text("closing words"),
                ])
            } else {
                SequencedRecognizer::new([
                    SequencedOutcome::Text(concat!(
                        "please keep all of these words please keep all of these words please keep all of these words please keep all of these words",
                        " shared two"
                    )),
                    SequencedOutcome::Text("shared two three four"),
                    SequencedOutcome::Text("three four five six"),
                    SequencedOutcome::Text("five six seven eight"),
                    SequencedOutcome::Text("seven eight closing words"),
                ])
            };
            let accumulator = retained.then(|| PartialAccumulator {
                text: REPEATED.to_owned(),
                stable_end: Duration::from_secs(120),
                accepted_through: Duration::from_secs(120),
                timestamp_stable: true,
                last_boundary: Some(BoundaryKind::Silence),
                next_sequence: 40,
                ..PartialAccumulator::default()
            });
            let recognized = transcribe_extended_accurate_with_source(
                &recognizer,
                accumulator,
                FinalAudioStats {
                    total_samples: 16_000 * 130,
                    peak_retained_samples: 16_000 * 45,
                    auto_stopped: false,
                },
                if retained { 16_000 * 118 } else { 0 },
                "en",
                DictationId(93),
                |range| {
                    AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                        .map_err(|error| error.to_string())
                },
            )
            .unwrap();
            let expected = if retained {
                format!("{REPEATED} closing words")
            } else {
                format!("{REPEATED} shared two three four five six seven eight closing words")
            };
            assert_eq!(recognized.text, expected);
            assert_eq!(
                recognizer.clip_lengths.borrow().len(),
                if retained { 2 } else { 5 }
            );
            if retained {
                assert_eq!(
                    *recognizer.clip_lengths.borrow(),
                    vec![16_000 * 12, 16_000 * 10]
                );
            }
            assert_repeated_speech_delivery(recognized);
        }
    }

    #[test]
    fn extended_accurate_reads_only_the_unresolved_tail_after_120_seconds() {
        let recognizer = CountingRecognizer::returning("tail text");
        let accumulator = PartialAccumulator {
            text: "stable text".to_owned(),
            stable_end: Duration::from_secs(120),
            accepted_through: Duration::from_secs(120),
            timestamp_stable: true,
            last_boundary: Some(BoundaryKind::Silence),
            next_sequence: 6,
            ..PartialAccumulator::default()
        };
        let requested = RefCell::new(Vec::new());
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: 16_000 * 130,
                peak_retained_samples: 16_000 * 120,
                auto_stopped: false,
            },
            16_000 * 118,
            "en",
            DictationId(91),
            |range| {
                requested.borrow_mut().push(range);
                AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();
        assert_eq!(
            requested.borrow().as_slice(),
            &[SampleRange::new(16_000 * 118, 16_000 * 130).unwrap()]
        );
        assert_eq!(
            recognizer.clip_lengths.borrow().as_slice(),
            &[16_000 * 12, 16_000 * 10]
        );
        assert_eq!(transcript.text, "stable text tail text");
        assert_eq!(transcript.audio_duration, Duration::from_secs(130));
    }

    #[test]
    fn extended_accurate_preserves_committed_text_after_a_late_partial_failure() {
        let recognizer = CountingRecognizer::returning("stable seam final words");
        let accumulator = PartialAccumulator {
            text: "stable seam".to_owned(),
            stable_end: Duration::from_secs(120),
            accepted_through: Duration::from_secs(120),
            timestamp_stable: true,
            last_boundary: Some(BoundaryKind::Forced),
            next_sequence: 40,
            degraded: Some("partial_recognition_failed"),
            ..PartialAccumulator::default()
        };
        let requested = RefCell::new(Vec::new());
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: 16_000 * 130,
                peak_retained_samples: 16_000 * 45,
                auto_stopped: false,
            },
            16_000 * 118,
            "en",
            DictationId(93),
            |range| {
                requested.borrow_mut().push(range);
                AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(transcript.text, "stable seam final words");
        assert_eq!(
            requested.borrow().as_slice(),
            &[SampleRange::new(16_000 * 118, 16_000 * 130).unwrap()]
        );
    }

    #[test]
    fn retained_tail_retries_only_unowned_audio_instead_of_appending_overlap() {
        for (retry, expected) in [
            (
                SequencedOutcome::Text("then continue"),
                "we repeat repeat then continue",
            ),
            (
                SequencedOutcome::Failure,
                "we repeat repeat repeat then continue",
            ),
        ] {
            let recognizer =
                SequencedRecognizer::new([SequencedOutcome::Text("repeat then continue"), retry]);
            let accumulator = PartialAccumulator {
                text: "we repeat repeat".to_owned(),
                stable_end: Duration::from_secs(180),
                accepted_through: Duration::from_secs(180),
                timestamp_stable: true,
                next_sequence: 60,
                ..PartialAccumulator::default()
            };
            let transcript = transcribe_extended_accurate_with_source(
                &recognizer,
                Some(accumulator),
                FinalAudioStats {
                    total_samples: 16_000 * 183,
                    peak_retained_samples: 16_000 * 45,
                    auto_stopped: false,
                },
                16_000 * 178,
                "en",
                DictationId(940),
                |range| {
                    AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                        .map_err(|error| error.to_string())
                },
            )
            .unwrap();
            assert_eq!(transcript.text, expected);
            assert_eq!(
                *recognizer.clip_lengths.borrow(),
                vec![16_000 * 5, 16_000 * 3]
            );
        }
    }

    #[test]
    fn qa_quiet_unowned_tail_is_not_discarded_after_loud_overlap() {
        let recognizer = SequencedRecognizer::new([
            SequencedOutcome::Text("repeat then continue"),
            SequencedOutcome::Text("then continue"),
        ]);
        let accumulator = PartialAccumulator {
            text: "we repeat repeat".to_owned(),
            stable_end: Duration::from_secs(180),
            accepted_through: Duration::from_secs(180),
            timestamp_stable: true,
            next_sequence: 60,
            ..PartialAccumulator::default()
        };
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: 16_000 * 183,
                peak_retained_samples: 16_000 * 45,
                auto_stopped: false,
            },
            16_000 * 178,
            "en",
            DictationId(941),
            |range| {
                let mut samples = vec![0.0005; range.len() as usize];
                // Already-owned overlap is loud; newly spoken words are quiet.
                for sample in samples.iter_mut().take(16_000 * 2) {
                    *sample = 0.2;
                }
                AudioClip::new(samples, 16_000).map_err(|e| e.to_string())
            },
        )
        .unwrap();
        assert_eq!(transcript.text, "we repeat repeat then continue");
    }

    #[test]
    fn qa_short_speech_in_mostly_silent_tail_is_not_treated_as_silence() {
        let recognizer = SequencedRecognizer::new([
            SequencedOutcome::Text("repeat then continue"),
            SequencedOutcome::Text("then continue"),
        ]);
        let accumulator = PartialAccumulator {
            text: "we repeat repeat".to_owned(),
            stable_end: Duration::from_secs(180),
            accepted_through: Duration::from_secs(180),
            timestamp_stable: true,
            next_sequence: 60,
            ..PartialAccumulator::default()
        };
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: 16_000 * 183,
                peak_retained_samples: 16_000 * 45,
                auto_stopped: false,
            },
            16_000 * 178,
            "en",
            DictationId(942),
            |range| {
                // A brief voiced interval is above the default minimum RMS,
                // but averaging it with the silent overlap lowers tail RMS.
                let mut samples = vec![0.0; range.len() as usize];
                samples[16_000 * 2..16_000 * 2 + 1_600].fill(0.006);
                AudioClip::new(samples, 16_000).map_err(|error| error.to_string())
            },
        )
        .unwrap();
        assert_eq!(transcript.text, "we repeat repeat then continue");
    }

    #[test]
    fn retained_accurate_ambiguous_seam_keeps_both_owned_sides() {
        let recognizer = CountingRecognizer::returning("unrelated final words");
        let accumulator = PartialAccumulator {
            text: "committed prefix".to_owned(),
            stable_end: Duration::from_secs(180),
            accepted_through: Duration::from_secs(180),
            timestamp_stable: true,
            last_boundary: Some(BoundaryKind::Forced),
            next_sequence: 60,
            ..PartialAccumulator::default()
        };
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: 16_000 * 183,
                peak_retained_samples: 16_000 * 45,
                auto_stopped: false,
            },
            16_000 * 178,
            "en",
            DictationId(94),
            |range| {
                AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(transcript.text, "committed prefix unrelated final words");
    }

    #[test]
    fn three_hour_accurate_release_decodes_only_constant_repair_overlap() {
        let recognizer = CountingRecognizer::returning("closing phrase");
        let total = 16_000 * 3 * 60 * 60;
        let accepted = total - 16_000;
        let accumulator = PartialAccumulator {
            text: "three hour prefix".to_owned(),
            stable_end: canonical_duration(accepted),
            accepted_through: canonical_duration(accepted),
            timestamp_stable: true,
            last_boundary: Some(BoundaryKind::Forced),
            next_sequence: 3_600,
            ..PartialAccumulator::default()
        };
        let requested = RefCell::new(Vec::new());
        let transcript = transcribe_extended_accurate_with_source(
            &recognizer,
            Some(accumulator),
            FinalAudioStats {
                total_samples: total,
                peak_retained_samples: 16_000 * 45,
                auto_stopped: false,
            },
            accepted - ACCURATE_REPAIR_OVERLAP_SAMPLES,
            "en",
            DictationId(95),
            |range| {
                requested.borrow_mut().push(range);
                AudioClip::new(vec![0.2; range.len() as usize], 16_000)
                    .map_err(|error| error.to_string())
            },
        )
        .unwrap();

        assert_eq!(requested.borrow().len(), 1);
        assert_eq!(
            requested.borrow()[0].len(),
            ACCURATE_REPAIR_OVERLAP_SAMPLES + 16_000
        );
        assert_eq!(recognizer.clip_lengths.borrow()[0], 16_000 * 3);
        assert_eq!(transcript.audio_duration, Duration::from_secs(3 * 60 * 60));
    }

    #[test]
    fn degraded_instant_recovery_visits_long_audio_sequentially_with_bounded_reads() {
        let total = 16_000 * 185 + 7;
        let maximum = 16_000 * 30;
        let mut ranges = Vec::new();
        for_each_bounded_range(total, maximum, |range| {
            ranges.push(range);
            Ok(())
        })
        .unwrap();
        assert_eq!(ranges.first().unwrap().start(), 0);
        assert_eq!(ranges.last().unwrap().end(), total);
        assert!(ranges.iter().all(|range| range.len() <= maximum));
        assert!(
            ranges
                .windows(2)
                .all(|pair| pair[0].end() == pair[1].start())
        );
    }

    #[test]
    fn instant_owned_text_commits_repeated_phrases_and_silence_exactly_once() {
        let mut ownership = InstantTranscriptOwnership::default();
        assert!(ownership.commit(16_000, "yes yes").unwrap());
        assert!(ownership.commit(32_000, "").unwrap());
        assert!(ownership.commit(48_000, "yes yes").unwrap());
        assert!(!ownership.commit(48_000, "must not duplicate").unwrap());
        assert_eq!(ownership.text, "yes yes yes yes");
        assert_eq!(ownership.committed_through, 48_000);
    }

    #[test]
    fn instant_owned_text_rejects_stale_frontiers_without_losing_committed_text() {
        let mut ownership = InstantTranscriptOwnership::default();
        ownership.commit(16_000 * 30, "already safe").unwrap();
        assert!(ownership.commit(16_000 * 29, "stale").is_err());
        assert_eq!(ownership.text, "already safe");
        assert_eq!(ownership.committed_through, 16_000 * 30);
    }

    #[test]
    fn forced_instant_rollover_retains_a_word_that_crosses_the_overlap_cutoff() {
        let rate = u64::from(WHISPER_SAMPLE_RATE);
        let terminal = VoskFinalizedSegment {
            text: "safe crossing trailing".to_owned(),
            start_sample: 0,
            end_sample: 30 * rate,
            words: vec![
                phorminx_vosk::FinalizedWord {
                    text: "safe".to_owned(),
                    start_sample: 27 * rate,
                    end_sample: 27 * rate + 14_400,
                },
                phorminx_vosk::FinalizedWord {
                    text: "crossing".to_owned(),
                    start_sample: 27 * rate + 14_400,
                    end_sample: 28 * rate + 6_400,
                },
                phorminx_vosk::FinalizedWord {
                    text: "trailing".to_owned(),
                    start_sample: 29 * rate,
                    end_sample: 30 * rate,
                },
            ],
        };
        let plan = plan_instant_rollover(0, 0, 30 * rate, (30 * rate) as usize, &terminal).unwrap();
        assert_eq!(plan.stable_text, "safe");
        assert_eq!(plan.committed_through, 27 * rate + 14_400);
        assert_eq!(
            30 * rate - plan.replay_offset as u64,
            2 * rate + 1_600,
            "the complete crossing word stays in the replay tail"
        );
    }

    #[test]
    fn continuous_multi_hour_rollover_emits_acks_reclaims_and_releases_only_the_tail() {
        struct SimulatedCapture {
            chunks: VecDeque<SampleRange>,
            retained_from: u64,
            total: u64,
            peak_retained: u64,
        }

        impl SimulatedCapture {
            fn accept(&mut self, samples: u64) {
                let end = self.total + samples;
                while self.total < end {
                    let chunk_end = end.min(self.total + 4_096);
                    self.chunks
                        .push_back(SampleRange::new(self.total, chunk_end).unwrap());
                    self.total = chunk_end;
                }
                self.peak_retained = self
                    .peak_retained
                    .max(self.chunks.iter().map(|chunk| chunk.len()).sum());
                self.assert_contiguous();
            }

            fn apply(&mut self, event: WorkerEvent) {
                let WorkerEvent::InstantCommitted {
                    committed_through, ..
                } = event
                else {
                    panic!("expected Instant ownership ACK");
                };
                assert!(committed_through >= self.retained_from);
                assert!(committed_through <= self.total);
                while self
                    .chunks
                    .front()
                    .is_some_and(|chunk| chunk.end() <= committed_through)
                {
                    self.chunks.pop_front();
                }
                if let Some(front) = self.chunks.front_mut()
                    && front.start() < committed_through
                {
                    *front = SampleRange::new(committed_through, front.end()).unwrap();
                }
                self.retained_from = committed_through;
                self.assert_contiguous();
            }

            fn assert_contiguous(&self) {
                if self.retained_from == self.total {
                    assert!(self.chunks.is_empty());
                    return;
                }
                assert_eq!(self.chunks.front().unwrap().start(), self.retained_from);
                assert_eq!(self.chunks.back().unwrap().end(), self.total);
                assert!(
                    self.chunks
                        .iter()
                        .zip(self.chunks.iter().skip(1))
                        .all(|(left, right)| left.end() == right.start())
                );
            }
        }

        let mut ownership = InstantTranscriptOwnership::default();
        let mut capture = SimulatedCapture {
            chunks: VecDeque::new(),
            retained_from: 0,
            total: 0,
            peak_retained: 0,
        };
        let (events, received) = mpsc::channel();
        let mut checkpoint_count = 0;
        let target_total = u64::from(WHISPER_SAMPLE_RATE) * 60 * 60 * 3;
        let mut rollovers = 0;

        while capture.total < target_total {
            let buffered = capture.total - ownership.committed_through;
            capture.accept(INSTANT_ROLLOVER_TARGET_SAMPLES - buffered);
            assert!(instant_rollover_due(
                capture.total,
                ownership.committed_through
            ));
            let decoder_origin = ownership.committed_through;
            let words = (0..30_u64)
                .map(|second| phorminx_vosk::FinalizedWord {
                    text: format!("word{second}"),
                    start_sample: second * u64::from(WHISPER_SAMPLE_RATE),
                    end_sample: (second + 1) * u64::from(WHISPER_SAMPLE_RATE),
                })
                .collect::<Vec<_>>();
            let terminal = VoskFinalizedSegment {
                text: words
                    .iter()
                    .map(|word| word.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
                start_sample: 0,
                end_sample: INSTANT_ROLLOVER_TARGET_SAMPLES,
                words,
            };
            let plan = plan_instant_rollover(
                decoder_origin,
                ownership.committed_through,
                capture.total,
                INSTANT_ROLLOVER_TARGET_SAMPLES as usize,
                &terminal,
            )
            .unwrap();
            assert_eq!(
                INSTANT_ROLLOVER_TARGET_SAMPLES - plan.replay_offset as u64,
                INSTANT_ROLLOVER_OVERLAP_SAMPLES
            );
            publish_instant_commit(
                &mut ownership,
                &mut checkpoint_count,
                DictationId(77),
                plan.committed_through,
                &plan.stable_text,
                &events,
            )
            .unwrap();
            capture.apply(received.recv().unwrap());
            assert_eq!(capture.retained_from, ownership.committed_through);
            rollovers += 1;
        }

        assert!(rollovers > 300);
        assert_eq!(checkpoint_count, rollovers);
        assert_eq!(
            capture.peak_retained, INSTANT_ROLLOVER_TARGET_SAMPLES,
            "worker ACKs bound capture ownership even without silence"
        );

        let release_tail = u64::from(WHISPER_SAMPLE_RATE) * 7;
        capture.accept(release_tail);
        let mut recovery = Vec::new();
        for_each_bounded_range_from(capture.retained_from, capture.total, 16_000 * 30, |range| {
            recovery.push(range);
            Ok(())
        })
        .unwrap();
        assert_eq!(
            recovery,
            [SampleRange::new(capture.retained_from, capture.total).unwrap()]
        );
    }

    #[test]
    fn instant_tail_recovery_never_reopens_reclaimed_sample_zero() {
        let total = u64::from(WHISPER_SAMPLE_RATE) * 60 * 60 * 3;
        let retained_from = total - u64::from(WHISPER_SAMPLE_RATE) * 12;
        let maximum = u64::from(WHISPER_SAMPLE_RATE) * 30;
        let mut ranges = Vec::new();
        for_each_bounded_range_from(retained_from, total, maximum, |range| {
            ranges.push(range);
            Ok(())
        })
        .unwrap();
        assert_eq!(ranges, [SampleRange::new(retained_from, total).unwrap()]);
        assert_ne!(ranges[0].start(), 0);
    }

    #[test]
    fn persisted_release_lifecycle_includes_audio_finalization_and_terminal_insert() {
        let path = std::env::temp_dir().join(format!(
            "phorminx-release-timing-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_file(&path);
        let persistence = Persistence::open(&path).unwrap();
        persistence
            .history()
            .set_retention(RetentionPolicy::Indefinite, now_ms())
            .unwrap();
        let released_at = Instant::now();
        let mut processed = process_transcript(
            transcript("timed"),
            "en",
            &WorkerFormatting {
                passes: 1,
                profile: FormatProfile::Raw,
                model: None,
                model_identity: None,
                keep_alive: KeepAlive::UnloadAfterRequest,
            },
            None,
            &[],
            None,
            &CancellationToken::new(),
        );
        processed.terminal = TerminalMetadata {
            checkpoint_count: Some(7),
            checkpoint_repair_count: Some(1),
            peak_retained_audio_ms: Some(120_000),
            formatting_chunk_count: Some(3),
            auto_stopped: Some(false),
            formatting_style: Some(FormattingStyle::Balanced),
        };
        processed.lifecycle = Some(LifecycleTiming {
            release: ReleaseTiming {
                released_at,
                audio_finalized_at: released_at + Duration::from_millis(11),
            },
            worker_started_at: released_at + Duration::from_millis(19),
            worker_completed_at: released_at + Duration::from_millis(73),
        });
        assert!(
            persist_transcript(
                &persistence,
                &processed,
                released_at + Duration::from_millis(80),
                released_at + Duration::from_millis(91),
            )
            .unwrap()
        );
        let record = persistence.history().recent(1).unwrap().remove(0);
        assert_eq!(
            record.dictation.timings.audio_finalization_duration_ms,
            Some(11)
        );
        assert_eq!(record.dictation.timings.worker_queue_duration_ms, Some(8));
        assert_eq!(record.dictation.timings.insertion_duration_ms, Some(11));
        assert_eq!(
            record.dictation.timings.release_to_insert_duration_ms,
            Some(91)
        );
        assert_eq!(
            persistence.history().terminal_metadata(record.id).unwrap(),
            Some(processed.terminal)
        );
        drop(persistence);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn history_keeps_a_style_only_when_it_formatted_the_text() {
        let custom = FormatProfile::Custom("Write it as a haiku.".to_owned());
        assert_eq!(applied_formatting(&FormatProfile::Raw, false), None);
        assert_eq!(
            applied_formatting(&FormatProfile::Light, false),
            Some(FormattingStyle::Light)
        );
        for (profile, style) in [
            (FormatProfile::Balanced, FormattingStyle::Balanced),
            (FormatProfile::Strong, FormattingStyle::Strong),
            (FormatProfile::Structured, FormattingStyle::Structured),
            (custom, FormattingStyle::Custom),
        ] {
            assert_eq!(applied_formatting(&profile, true), Some(style));
            assert_eq!(applied_formatting(&profile, false), None);
        }

        let process = |profile| {
            process_transcript(
                transcript("hello there"),
                "en",
                &WorkerFormatting {
                    passes: 1,
                    profile,
                    model: None,
                    model_identity: None,
                    keep_alive: KeepAlive::UnloadAfterRequest,
                },
                None,
                &[],
                None,
                &CancellationToken::new(),
            )
        };
        assert_eq!(process(FormatProfile::Raw).terminal.formatting_style, None);
        assert_eq!(
            process(FormatProfile::Light).terminal.formatting_style,
            Some(FormattingStyle::Light)
        );
        // The model could not be reached, so the plain text was kept.
        let fallback = process(FormatProfile::Balanced);
        assert_eq!(fallback.terminal.formatting_style, None);
        assert_eq!(fallback.cleaned_text, None);
    }

    #[test]
    fn successful_clipboard_only_with_disabled_retention_never_claims_history_change() {
        let directory = tempfile::tempdir().unwrap();
        let persistence = Persistence::open(directory.path().join("history.db")).unwrap();
        persistence
            .history()
            .set_retention(RetentionPolicy::Disabled, now_ms())
            .unwrap();
        let now = Instant::now();
        let processed = process_transcript(
            transcript("private transient text"),
            "en",
            &WorkerFormatting {
                passes: 1,
                profile: FormatProfile::Raw,
                model: None,
                model_identity: None,
                keep_alive: KeepAlive::UnloadAfterRequest,
            },
            None,
            &[],
            None,
            &CancellationToken::new(),
        );
        let outcome = terminal_outcome(&[RuntimeNotice::ClipboardReady {
            id: DictationId(41),
            reason: "clipboard-only",
        }]);

        assert!(outcome.is_success());
        assert!(!persist_transcript(&persistence, &processed, now, now).unwrap());
        assert_eq!(persistence.history().count().unwrap(), 0);
    }

    #[test]
    fn instant_continuity_accepts_44k1_and_48k_callback_boundaries() {
        for sample_rate in [44_100, 48_000] {
            let native = (0..sample_rate)
                .map(|index| {
                    ((index as f32 * 2.0 * std::f32::consts::PI * 233.0) / sample_rate as f32).sin()
                        * 0.2
                })
                .collect::<Vec<_>>();
            let archival = phorminx_audio::resample(&native, sample_rate, 16_000).unwrap();
            let clip = AudioClip::new(archival, 16_000).unwrap();
            assert!(instant_stream_is_continuous(
                u64::from(sample_rate - 256),
                sample_rate,
                &native[..2_048],
                &clip,
            ));
        }
    }

    #[test]
    fn instant_continuity_rejects_dropped_mismatched_and_late_batches() {
        let native = (0..48_000)
            .map(|index| ((index as f32) / 37.0).sin() * 0.2)
            .collect::<Vec<_>>();
        let clip = AudioClip::new(
            phorminx_audio::resample(&native, 48_000, 16_000).unwrap(),
            16_000,
        )
        .unwrap();
        let mismatched = native[..2_048].iter().rev().copied().collect::<Vec<_>>();
        assert!(!instant_stream_is_continuous(
            24_000,
            48_000,
            &mismatched,
            &clip,
        ));
        assert!(!instant_stream_is_continuous(
            48_100,
            48_000,
            &native[..2_048],
            &clip,
        ));
        assert!(!instant_stream_is_continuous(1_000, 48_000, &[], &clip));
    }

    #[test]
    fn instant_rejects_profile_language_that_does_not_match_resident_model() {
        assert!(profile_language_matches_resident_model(
            RecognitionMode::Instant,
            "en",
            "EN"
        ));
        assert!(!profile_language_matches_resident_model(
            RecognitionMode::Instant,
            "en",
            "pt-br"
        ));
        assert!(profile_language_matches_resident_model(
            RecognitionMode::Accurate,
            "en",
            "pt-br"
        ));
    }

    #[test]
    fn existing_incompatible_profile_blocks_before_any_runtime_work() {
        let path = std::env::temp_dir().join(format!(
            "phorminx-profile-language-gate-{}-{}.db",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_file(&path);
        let persistence = Persistence::open(&path).unwrap();
        persistence
            .app_profiles()
            .upsert(&AppProfile {
                executable: ExecutableIdentity::new("code.exe").unwrap(),
                formatting_style: FormattingStyle::Light,
                custom_instructions: None,
                language: Some("pt-br".to_owned()),
                insertion_preference: InsertionPreference::Automatic,
                deny: false,
            })
            .unwrap();
        let mut settings = Settings::default();
        settings.recognition.mode = RecognitionMode::Instant;
        settings.recognition.language = "en".to_owned();

        let context = DictationContext::for_executable(
            DictationContext::global(&settings, None).unwrap(),
            Some("code.exe".to_owned()),
            &persistence,
            &settings,
        )
        .unwrap();
        assert_eq!(
            context.activation_block,
            Some(ActivationBlockReason::InstantLanguageMismatch)
        );
        assert_eq!(
            context.activation_block.unwrap().label(),
            "instant_language_mismatch"
        );
        assert!(!context.activation_block.unwrap().message().is_empty());

        // This is the same gate used by the event loop before it configures the
        // runtime or calls `hold_started`. None of those effects are eligible.
        let recording_starts = Cell::new(0);
        let stt_submissions = Cell::new(0);
        let insertions = Cell::new(0);
        if context.activation_block.is_none() {
            recording_starts.set(recording_starts.get() + 1);
            stt_submissions.set(stt_submissions.get() + 1);
            insertions.set(insertions.get() + 1);
        }
        assert_eq!(recording_starts.get(), 0);
        assert_eq!(stt_submissions.get(), 0);
        assert_eq!(insertions.get(), 0);

        drop(persistence);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn only_successful_terminal_outcomes_are_latency_and_history_eligible() {
        let id = DictationId(7);
        let cases: Vec<(RuntimeNotice<&str>, TerminalOutcome, bool)> = vec![
            (
                RuntimeNotice::Inserted {
                    id,
                    inference_time: Duration::from_millis(2),
                },
                TerminalOutcome::Inserted,
                true,
            ),
            (
                RuntimeNotice::ClipboardReady {
                    id,
                    reason: "clipboard",
                },
                TerminalOutcome::ClipboardReady,
                true,
            ),
            (
                RuntimeNotice::NoSpeech {
                    id,
                    event: "silence_rejected",
                },
                TerminalOutcome::EmptyTranscript,
                false,
            ),
            (
                RuntimeNotice::Failure {
                    id: Some(id),
                    event: "insertion_failed",
                    message: "content-free test failure".to_owned(),
                },
                TerminalOutcome::InsertionFailed,
                false,
            ),
            (
                RuntimeNotice::StaleTranscription {
                    id,
                    state: RuntimeState::Idle,
                },
                TerminalOutcome::Stale,
                false,
            ),
        ];

        for (notice, expected, eligible) in cases {
            let outcome = terminal_outcome(&[notice]);
            assert_eq!(outcome, expected);
            assert_eq!(outcome.is_success(), eligible);
        }
        let other = terminal_outcome::<&str>(&[]);
        assert_eq!(other, TerminalOutcome::OtherFailure);
        assert!(!other.is_success());
    }

    #[test]
    fn resident_loader_loads_and_probes_exactly_once_then_retains_value() {
        let loads = Cell::new(0);
        let probes = Cell::new(0);
        let resident = load_and_probe_resident(
            || {
                loads.set(loads.get() + 1);
                Ok::<_, ()>("resident")
            },
            |loaded| {
                assert_eq!(*loaded, "resident");
                probes.set(probes.get() + 1);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(resident, "resident");
        assert_eq!(loads.get(), 1);
        assert_eq!(probes.get(), 1);
    }

    #[test]
    fn active_shell_uses_resident_instant_readiness_without_another_load() {
        assert_eq!(
            active_shell_vosk_probe(RecognitionMode::Instant),
            UiVoskProbe::ResidentReady
        );
        assert_eq!(
            active_shell_vosk_probe(RecognitionMode::Accurate),
            UiVoskProbe::LayoutOnly
        );
        assert_eq!(setup_shell_vosk_probe(), UiVoskProbe::FullValidation);
    }

    #[test]
    fn legacy_settings_errors_do_not_render_source_paths() {
        let private = PathBuf::from(r"C:\Users\Private\settings.toml");
        let error = anyhow::Error::new(phorminx_app::settings::SettingsError::InvalidSettingsPath(
            private.clone(),
        ))
        .context("Settings could not be saved.");
        let rendered = user_safe_settings_error(&error);
        assert_eq!(rendered, "Settings could not be saved.");
        assert!(!rendered.contains(&private.display().to_string()));
    }

    #[test]
    fn busy_instant_worker_delays_live_audio_without_degrading() {
        fn batch(value: f32, len: usize) -> InstantBatch {
            InstantBatch {
                samples: vec![value; len],
                sample_rate: 16_000,
                dropped_samples: 0,
            }
        }
        let mut pump = InstantPump::default();
        let mut delivered = Vec::new();
        assert!(pump.submit(batch(1.0, 400), |start, sent| {
            delivered.push((start, sent.samples.len()));
            InstantSend::Sent
        }));
        // Vosk is finalizing an endpoint and the queue is full: the batch
        // comes back and waits for the next tick instead of ending the
        // dictation, which is what made quiet starts report "no speech".
        assert!(!pump.submit(batch(2.0, 300), |_, held| InstantSend::Busy(held)));
        assert!(!pump.degraded);
        let held = pump.pending.take().unwrap();
        assert_eq!(held.samples, vec![2.0; 300]);
        assert!(pump.submit(held, |start, sent| {
            delivered.push((start, sent.samples.len()));
            InstantSend::Sent
        }));
        assert!(pump.submit(batch(3.0, 200), |start, sent| {
            delivered.push((start, sent.samples.len()));
            InstantSend::Sent
        }));
        assert_eq!(delivered, [(0, 400), (400, 300), (700, 200)]);

        // A new dictation starts from a clean stream.
        pump.pending = Some(batch(9.0, 5));
        assert_eq!(pump.reset_for(DictationId(2)), None);
        assert!(pump.pending.is_none() && !pump.begun && pump.submitted_through == 0);

        // Only a worker that is gone ends the live stream.
        assert!(!pump.submit(batch(4.0, 10), |_, _| InstantSend::Unavailable));
        assert!(pump.degraded);
    }

    #[test]
    fn requested_restart_survives_a_cleanup_error_and_is_logged() {
        let directory = tempfile::tempdir().unwrap();
        let log = LifecycleLog::for_settings(&directory.path().join("settings.toml")).unwrap();
        let released = Cell::new(false);
        let spawned = Cell::new(false);
        let claim = RestartClaim::default();
        let result = finish_runtime_exit_with(
            Some(&log),
            Some(&claim),
            Some(anyhow!("failed to stop the global hotkey")),
            || released.set(true),
            || {
                assert!(
                    released.get(),
                    "the instance slot is released before spawning"
                );
                spawned.set(true);
                Ok(4242)
            },
        );
        assert!(
            result.is_ok(),
            "a reopening app must not raise the fatal dialog"
        );
        assert!(spawned.get());
        let text = std::fs::read_to_string(log.path()).unwrap();
        assert!(text.contains("event=runtime_exit restart_requested=true cleanup_error=true"));
        assert!(text.contains("failed to stop the global hotkey"));
        assert!(text.contains("event=runtime_restart_spawned pid=4242 by=exit"));
    }

    #[test]
    fn quit_without_restart_keeps_reporting_cleanup_errors() {
        let spawned = Cell::new(false);
        let result = finish_runtime_exit_with(
            None,
            None,
            Some(anyhow!("cleanup failed")),
            || {},
            || {
                spawned.set(true);
                Ok(1)
            },
        );
        assert!(result.is_err());
        assert!(!spawned.get());
        assert!(finish_runtime_exit_with(None, None, None, || {}, || Ok(1)).is_ok());
    }

    #[test]
    fn failed_restart_spawn_is_reported_and_only_claimed_once() {
        let claim = RestartClaim::default();
        let result =
            finish_runtime_exit_with(None, Some(&claim), None, || {}, || Err(anyhow!("denied")));
        assert!(result.unwrap_err().to_string().contains("denied"));

        // The watchdog already spawned a replacement: the exit path must not
        // start a second one.
        let claim = RestartClaim::default();
        assert!(claim.claim());
        let spawned = Cell::new(false);
        finish_runtime_exit_with(
            None,
            Some(&claim),
            None,
            || {},
            || {
                spawned.set(true);
                Ok(1)
            },
        )
        .unwrap();
        assert!(!spawned.get());
    }

    #[test]
    fn restarted_process_waits_for_the_same_profile() {
        let arguments = restart_arguments(Path::new(r"C:\QA\settings.toml"));
        assert_eq!(
            arguments,
            [
                std::ffi::OsString::from("--config"),
                r"C:\QA\settings.toml".into(),
                "--restarted".into()
            ]
        );
        let cli = Cli::try_parse_from(
            std::iter::once(std::ffi::OsString::from("phorminx")).chain(arguments),
        )
        .unwrap();
        assert!(cli.restarted);
        assert_eq!(
            cli.config.as_deref(),
            Some(Path::new(r"C:\QA\settings.toml"))
        );
    }

    #[test]
    fn shutdown_watchdog_exits_only_when_cleanup_hangs() {
        let (exited_tx, exited_rx) = mpsc::channel();
        let watchdog =
            ShutdownWatchdog::arm_with(Duration::from_millis(50), None, None, move |code| {
                let _ = exited_tx.send(code);
            });
        assert_eq!(exited_rx.recv_timeout(Duration::from_secs(5)), Ok(1));
        watchdog.disarm();

        let (exited_tx, exited_rx) = mpsc::channel();
        let watchdog =
            ShutdownWatchdog::arm_with(Duration::from_millis(200), None, None, move |code| {
                let _ = exited_tx.send(code);
            });
        watchdog.disarm();
        assert!(exited_rx.recv_timeout(Duration::from_millis(500)).is_err());
    }
}
