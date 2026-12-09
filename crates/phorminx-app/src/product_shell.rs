//! Durable unified product shell hosted beside the latency-sensitive runtime loop.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use eframe::egui::{self, Vec2, ViewportCommand};
use phorminx_ollama::{ClientTimeouts, OllamaClient, OllamaEndpoint};
use phorminx_persistence::{CasePolicy, FormattingStyle, InsertionPreference};
use phorminx_ui::theme::ThemeMode;
use phorminx_ui::{
    AccurateBackend as ShellAccurateBackend, AccurateModel as ShellAccurateModel,
    AppearancePreference as ShellAppearance, ApplicationProfile,
    FormattingStrength as ShellFormatting, HistoryItem, HistoryVariant, HistoryVariantAvailability,
    InlineNotice, LexiconCasePolicy, LexiconEntry, ModelSystem, NoticeKind,
    OllamaLifecycle as ShellLifecycle, PhorminxUi, ProfileInsertion, Readiness,
    RecognitionMode as ShellRecognitionMode, RecordingMode as ShellRecording, Route, RuntimeStatus,
    SettingsSnapshot, SetupCapability, SetupSnapshot, SetupStage, ShellEvent, ShellSnapshot,
    SystemReadiness,
};
use phorminx_whisper::WhisperReadiness;
use phorminx_windows::{SystemAppearance, system_appearance};

use crate::history_loader::{HistoryLoadIntent, HistoryLoadKey, HistoryLoadResult, HistoryLoader};
use crate::library_search::{
    LibrarySearchConfig, LibrarySearchUpdate, LibrarySearchWorker, embedding_identity,
};
use crate::settings::{
    AccurateBackendPreference, AccurateModelVariant, AppearancePreference as StoredAppearance,
    FormattingStrength, HistoryRetention, OllamaLifecycle, RecognitionMode, RecordingMode,
    Settings, SettingsStore,
};
use crate::setup_center::{BenchmarkUnavailable, SetupCenter};
use crate::setup_features::SetupFeatures;
use crate::ui_bridge::{
    DEFAULT_HISTORY_LIMIT, UiBridge, UiCommand, UiEffect, UiLexiconDraft, UiMutation,
    UiProfileDraft, UiReadinessSnapshot, UiReadinessState, UiRoute, UiRuntimeStatus, UiSnapshot,
    UiVoskProbe,
};
use phorminx_ui::{
    LibraryEmbeddingModel, LibraryIndexState, LibrarySearchMode, LibrarySearchStatus,
    LibrarySnapshot,
};

#[cfg(windows)]
use winit::platform::windows::EventLoopBuilderExtWindows;

#[derive(Clone, Debug)]
pub enum ProductShellControl {
    Feedback,
    FocusActions,
    StartMeeting,
    TriggerAction(phorminx_assistant::ActionConfig),
    Focus(UiRoute),
    SetRuntimeStatus(UiRuntimeStatus),
    Refresh,
    ModelDownloadProgress(u64),
    ModelDownloaded {
        path: PathBuf,
        variant: AccurateModelVariant,
    },
    ModelDownloadFailed,
    VoskInstallFailed(String),
    /// Vosk was installed without being selected.
    VoskInstalled,
    ActivationBlocked(String),
    /// Opens the review panel for the last dictation.
    OpenReview(Box<crate::review::ReviewSeed>),
    /// Outcome of a Replace request from the review panel.
    ReviewResult {
        notice: String,
        replaced_text: Option<String>,
    },
    /// Dictate a message to a messaging contact (launcher contacts panel).
    MessageContact {
        contact_id: i64,
    },
    /// Show the Messages page (the launcher's Messages key while messaging is
    /// off or has no contacts yet).
    OpenMessages,
    /// Investigations work from the launcher's investigations panel.
    Investigation(crate::launcher_investigations::InvestigationRequest),
    /// Run an approved integration action (an empty POST to the app) and
    /// confirm the outcome with a short toast.
    IntegrationTrigger {
        app_id: String,
        app_name: String,
        action_id: String,
    },
    Quit,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProductShellEvent {
    TestDictation,
    ShortcutCapture(bool),
    ChangeWhisperModel(AccurateModelVariant),
    InstallVerifiedVoskAssets,
    /// Install the Vosk assets without switching dictation to Instant
    /// (the Models page only installs; Settings › Models chooses).
    InstallVoskOnly,
    CancelWhisperModelDownload,
    RuntimeReloadRequested(UiMutation),
    ApplyLaunchAtLogin(bool),
    /// Exit the whole app, e.g. so a scheduled update can install.
    QuitRequested,
    Hidden,
    Failed(String),
    /// The review panel asked to replace the last pasted text with this.
    ReviewReplace(String),
}

pub struct ProductShell {
    controls: Sender<ProductShellControl>,
    events: Receiver<ProductShellEvent>,
    context: egui::Context,
    thread: Option<JoinHandle<()>>,
}

impl ProductShell {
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
            .name("phorminx-product-shell".to_owned())
            .spawn(move || {
                let result = run_shell(
                    store,
                    database_path,
                    initial_route,
                    initial_status,
                    initial_vosk_probe,
                    initially_visible,
                    loaded_whisper,
                    ShellChannels {
                        controls: control_rx,
                        events: event_tx.clone(),
                        ready: ready_tx,
                    },
                );
                if let Err(message) = result {
                    let _ = event_tx.send(ProductShellEvent::Failed(message));
                }
            })
            .map_err(|error| error.to_string())?;
        let context = ready_rx
            .recv()
            .map_err(|_| "the product shell exited during startup".to_owned())??;
        Ok(Self {
            controls: control_tx,
            events: event_rx,
            context,
            thread: Some(thread),
        })
    }

    pub fn send(&self, control: ProductShellControl) -> Result<(), String> {
        self.controls
            .send(control)
            .map_err(|_| "the product shell is unavailable".to_owned())?;
        self.context.request_repaint();
        Ok(())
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
        self.context.request_repaint();
        thread
            .join()
            .map_err(|_| "the product shell panicked".to_owned())
    }
}

impl Drop for ProductShell {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_shell(
    store: SettingsStore,
    database_path: PathBuf,
    initial_route: UiRoute,
    initial_status: UiRuntimeStatus,
    initial_vosk_probe: UiVoskProbe,
    initially_visible: bool,
    loaded_whisper: Option<WhisperReadiness>,
    channels: ShellChannels,
) -> Result<(), String> {
    let ShellChannels {
        controls,
        events,
        ready,
    } = channels;
    let bridge =
        UiBridge::open(store.clone(), database_path.clone()).map_err(|error| error.to_string())?;
    let history_loader = HistoryLoader::new(database_path.clone());
    let library_search = LibrarySearchWorker::spawn(database_path.clone()).ok();
    // Setup is an optional child subsystem. Failure to recover it must never
    // make dictation or the unified shell fail to start.
    let setup_center =
        SetupCenter::open(store.clone(), std::sync::Arc::new(BenchmarkUnavailable)).ok();
    let setup_features = SetupFeatures::open(
        store.clone(),
        bridge.settings(),
        initial_route == UiRoute::Setup && initially_visible,
    );
    let readiness = UiReadinessSnapshot::checking(bridge.settings(), &store);
    let snapshot = bridge
        .snapshot(initial_status, readiness.clone(), DEFAULT_HISTORY_LIMIT)
        .map_err(|error| error.to_string())?;
    let (readiness_tx, readiness_rx) = mpsc::sync_channel(1);
    let readiness_started = probe_readiness(
        bridge.settings().clone(),
        store.clone(),
        loaded_whisper.clone(),
        initial_vosk_probe,
        readiness_tx,
    );

    let placements =
        load_window_placements(&store.resolve_asset_path(Path::new("window-geometry.json")));
    let mut root_viewport = egui::ViewportBuilder::default()
        .with_title("Phorminx")
        .with_icon(
            eframe::icon_data::from_png_bytes(include_bytes!(
                "../../../design/brand/png/app/phorminx-app-256.png"
            ))
            .map_err(|error| format!("failed to decode the embedded window icon: {error}"))?,
        )
        .with_visible(initially_visible)
        .with_inner_size(placements.main.size)
        .with_min_inner_size(Vec2::new(900.0, 620.0))
        .with_maximized(placements.main.maximized)
        .with_resizable(true);
    if let Some(position) = placements.main.position {
        root_viewport = root_viewport.with_position(position);
    }
    let mut native_options = eframe::NativeOptions {
        viewport: root_viewport,
        centered: placements.main.position.is_none(),
        // The root can become the companion while the app is hidden. eframe's
        // single automatic root key would then overwrite the main placement.
        persist_window: false,
        // A separate eframe store prevents its old single-window placement
        // from overriding the two validated placements loaded above.
        persistence_path: Some(store.resolve_asset_path(Path::new("eframe-v2.ron"))),
        ..Default::default()
    };
    #[cfg(windows)]
    {
        native_options.event_loop_builder = Some(Box::new(|builder| {
            builder.with_any_thread(true);
        }));
    }
    let app = ProductShellApp::new(
        bridge,
        readiness,
        snapshot,
        initial_route,
        initial_status,
        controls,
        events,
        readiness_rx,
        store,
        loaded_whisper,
        history_loader,
        library_search,
        setup_center,
        setup_features,
        readiness_started,
        initially_visible,
    );
    eframe::run_native(
        "Phorminx",
        native_options,
        Box::new(move |creation| {
            let _ = ready.send(Ok(creation.egui_ctx.clone()));
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| error.to_string())
}

struct ShellChannels {
    controls: Receiver<ProductShellControl>,
    events: Sender<ProductShellEvent>,
    ready: mpsc::SyncSender<Result<egui::Context, String>>,
}

fn probe_readiness(
    settings: Settings,
    store: SettingsStore,
    loaded_whisper: Option<WhisperReadiness>,
    vosk_probe: UiVoskProbe,
    sender: mpsc::SyncSender<UiReadinessSnapshot>,
) -> bool {
    thread::Builder::new()
        .name("phorminx-readiness".to_owned())
        .spawn(move || {
            if matches!(
                settings.formatting.strength,
                FormattingStrength::Balanced
                    | FormattingStrength::Strong
                    | FormattingStrength::Structured
                    | FormattingStrength::Custom
            ) || settings.search.embedding_model.is_some()
            {
                crate::ollama_recovery::recover_local_ollama(&std::sync::atomic::AtomicBool::new(
                    false,
                ));
            }
            let ollama = OllamaClient::new(
                OllamaEndpoint::default(),
                ClientTimeouts {
                    connect: Duration::from_millis(500),
                    response_headers: Duration::from_secs(2),
                    response_body: Duration::from_secs(2),
                    overall: Duration::from_secs(3),
                },
            )
            .expect("the fixed readiness timeout policy is valid");
            let readiness = UiReadinessSnapshot::probe(
                &settings,
                &store,
                &ollama,
                loaded_whisper.as_ref(),
                vosk_probe,
            );
            let _ = sender.send(readiness);
        })
        .is_ok()
}

const AUTOMATIC_REFRESH_VOSK_PROBE: UiVoskProbe = UiVoskProbe::LayoutOnly;

struct ProductShellApp {
    vosk_models: crate::vosk_models::VoskModels,
    updates: crate::update_center::UpdateCenter,
    feedback: crate::feedback::FeedbackPanel,
    shell: PhorminxUi,
    bridge: UiBridge,
    readiness: UiReadinessSnapshot,
    route: UiRoute,
    runtime_status: UiRuntimeStatus,
    controls: Receiver<ProductShellControl>,
    events: Sender<ProductShellEvent>,
    readiness_rx: Receiver<UiReadinessSnapshot>,
    readiness_in_flight: bool,
    readiness_refresh_pending: bool,
    store: SettingsStore,
    loaded_whisper: Option<WhisperReadiness>,
    notice: Option<InlineNotice>,
    download_active: bool,
    quitting: bool,
    quit_pending: bool,
    history_loader: HistoryLoader,
    library_search: Option<LibrarySearchWorker>,
    library: LibrarySnapshot,
    library_generation: u64,
    library_selected_history: Option<i64>,
    setup_center: Option<SetupCenter>,
    setup_features: SetupFeatures,
    window_visible: bool,
    meeting_workspace: Option<crate::meeting_workspace::MeetingWorkspace>,
    meeting_snapshot: phorminx_ui::workspace::WorkspaceSnapshot,
    companion_open: bool,
    companion_hide_requested: bool,
    root_companion: bool,
    main_window_geometry: Option<MainWindowGeometry>,
    main_window_resting: MainWindowGeometry,
    companion_window_geometry: Option<MainWindowGeometry>,
    window_geometry_path: PathBuf,
    root_position_check_pending: bool,
    child_position_check_pending: bool,
}

#[derive(Clone, Copy, Debug)]
struct MainWindowGeometry {
    position: Option<egui::Pos2>,
    size: Vec2,
    maximized: bool,
}

#[derive(Clone, Copy, Debug)]
struct WindowPlacements {
    main: MainWindowGeometry,
    companion: Option<MainWindowGeometry>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MonitorWorkArea {
    rect: egui::Rect,
    primary: bool,
}

/// These coordinates are egui points in the viewport's current pixel scale.
/// In particular, negative coordinates on a monitor left of primary are valid.
#[cfg(windows)]
fn current_monitor_work_areas(pixels_per_point: f32) -> Vec<MonitorWorkArea> {
    use std::ffi::c_void;

    #[repr(C)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct MonitorInfo {
        size: u32,
        monitor: WinRect,
        work: WinRect,
        flags: u32,
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn EnumDisplayMonitors(
            dc: *mut c_void,
            clip: *const WinRect,
            callback: Option<
                unsafe extern "system" fn(*mut c_void, *mut c_void, *mut WinRect, isize) -> i32,
            >,
            data: isize,
        ) -> i32;
        fn GetMonitorInfoW(monitor: *mut c_void, info: *mut MonitorInfo) -> i32;
    }
    unsafe extern "system" fn collect(
        monitor: *mut c_void,
        _dc: *mut c_void,
        _rect: *mut WinRect,
        data: isize,
    ) -> i32 {
        // EnumDisplayMonitors invokes this synchronously before the borrowed
        // vector leaves scope. GetMonitorInfoW writes only our initialized C
        // struct and never retains its pointer.
        let areas = unsafe { &mut *(data as *mut Vec<(WinRect, bool)>) };
        let mut info = MonitorInfo {
            size: std::mem::size_of::<MonitorInfo>() as u32,
            monitor: WinRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            work: WinRect {
                left: 0,
                top: 0,
                right: 0,
                bottom: 0,
            },
            flags: 0,
        };
        if unsafe { GetMonitorInfoW(monitor, &mut info) } != 0 {
            areas.push((info.work, info.flags & 1 != 0));
        }
        1
    }
    if !pixels_per_point.is_finite() || pixels_per_point <= 0.0 {
        return Vec::new();
    }
    let mut raw = Vec::<(WinRect, bool)>::new();
    if unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(collect),
            (&mut raw as *mut Vec<(WinRect, bool)>) as isize,
        )
    } == 0
    {
        return Vec::new();
    }
    raw.into_iter()
        .filter_map(|(rect, primary)| {
            (rect.right > rect.left && rect.bottom > rect.top).then_some(MonitorWorkArea {
                rect: egui::Rect::from_min_max(
                    egui::pos2(
                        rect.left as f32 / pixels_per_point,
                        rect.top as f32 / pixels_per_point,
                    ),
                    egui::pos2(
                        rect.right as f32 / pixels_per_point,
                        rect.bottom as f32 / pixels_per_point,
                    ),
                ),
                primary,
            })
        })
        .collect()
}

#[cfg(windows)]
fn system_pixels_per_point() -> f32 {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetDpiForSystem() -> u32;
    }
    (unsafe { GetDpiForSystem() } as f32 / 96.0).max(1.0)
}

#[cfg(not(windows))]
fn current_monitor_work_areas(_pixels_per_point: f32) -> Vec<MonitorWorkArea> {
    Vec::new()
}

#[cfg(not(windows))]
fn system_pixels_per_point() -> f32 {
    1.0
}

fn titlebar_reachable(geometry: MainWindowGeometry, areas: &[MonitorWorkArea]) -> bool {
    let Some(position) = geometry.position else {
        return true;
    };
    let strip = egui::Rect::from_min_size(
        position + egui::vec2(24.0, 0.0),
        egui::vec2((geometry.size.x - 48.0).min(400.0), 36.0),
    );
    areas.iter().any(|area| {
        let visible = strip.intersect(area.rect);
        visible.width() >= 120.0 && visible.height() >= 24.0
    })
}

fn relocate_offscreen_geometry(
    geometry: MainWindowGeometry,
    min_size: Vec2,
    areas: &[MonitorWorkArea],
) -> Option<MainWindowGeometry> {
    if areas.is_empty() || titlebar_reachable(geometry, areas) {
        return None;
    }
    let area = areas
        .iter()
        .find(|area| area.primary)
        .unwrap_or(&areas[0])
        .rect;
    let available = (area.size() - Vec2::splat(32.0)).max(min_size);
    let size = geometry.size.min(available).max(min_size);
    let position = area.min + (area.size() - size) / 2.0;
    Some(MainWindowGeometry {
        position: Some(position),
        size,
        maximized: geometry.maximized,
    })
}

impl Default for WindowPlacements {
    fn default() -> Self {
        Self {
            main: MainWindowGeometry {
                position: None,
                size: Vec2::new(1120.0, 760.0),
                maximized: false,
            },
            companion: None,
        }
    }
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPlacement {
    x: Option<f32>,
    y: Option<f32>,
    width: f32,
    height: f32,
    maximized: bool,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct StoredWindowPlacements {
    schema_version: u32,
    main: StoredPlacement,
    companion: Option<StoredPlacement>,
}

impl StoredPlacement {
    fn from_geometry(geometry: MainWindowGeometry) -> Self {
        Self {
            x: geometry.position.map(|position| position.x),
            y: geometry.position.map(|position| position.y),
            width: geometry.size.x,
            height: geometry.size.y,
            maximized: geometry.maximized,
        }
    }

    fn into_geometry(self, min_size: Vec2) -> Option<MainWindowGeometry> {
        let size = Vec2::new(self.width, self.height);
        if !size.x.is_finite()
            || !size.y.is_finite()
            || size.x < min_size.x
            || size.y < min_size.y
            || size.x > 20_000.0
            || size.y > 20_000.0
        {
            return None;
        }
        let position = match (self.x, self.y) {
            (None, None) => None,
            (Some(x), Some(y))
                if x.is_finite()
                    && y.is_finite()
                    && x.abs() <= 100_000.0
                    && y.abs() <= 100_000.0 =>
            {
                Some(egui::pos2(x, y))
            }
            _ => return None,
        };
        Some(MainWindowGeometry {
            position,
            size,
            maximized: self.maximized,
        })
    }
}

fn load_window_placements(path: &Path) -> WindowPlacements {
    let fallback = WindowPlacements::default();
    let Ok(metadata) = std::fs::metadata(path) else {
        return fallback;
    };
    if metadata.len() > 4096 {
        return fallback;
    }
    let Ok(bytes) = std::fs::read(path) else {
        return fallback;
    };
    let Ok(saved) = serde_json::from_slice::<StoredWindowPlacements>(&bytes) else {
        return fallback;
    };
    if saved.schema_version != 1 {
        return fallback;
    }
    let mut placements = WindowPlacements {
        main: saved
            .main
            .into_geometry(Vec2::new(900.0, 620.0))
            .unwrap_or(fallback.main),
        companion: saved
            .companion
            .and_then(|geometry| geometry.into_geometry(COMPANION_MIN_SIZE)),
    };
    let areas = current_monitor_work_areas(system_pixels_per_point());
    let mut corrected = false;
    if let Some(geometry) =
        relocate_offscreen_geometry(placements.main, Vec2::new(900.0, 620.0), &areas)
    {
        placements.main = geometry;
        corrected = true;
    }
    if let Some(companion) = placements.companion
        && let Some(geometry) = relocate_offscreen_geometry(companion, COMPANION_MIN_SIZE, &areas)
    {
        placements.companion = Some(geometry);
        corrected = true;
    }
    if corrected {
        let _ = save_window_placements(path, placements);
    }
    placements
}

fn save_window_placements(path: &Path, placements: WindowPlacements) -> std::io::Result<()> {
    let Some(parent) = path.parent() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "missing parent",
        ));
    };
    std::fs::create_dir_all(parent)?;
    let saved = StoredWindowPlacements {
        schema_version: 1,
        main: StoredPlacement::from_geometry(placements.main),
        companion: placements.companion.map(StoredPlacement::from_geometry),
    };
    let bytes = serde_json::to_vec(&saved).map_err(std::io::Error::other)?;
    let temporary = path.with_extension(format!(
        "tmp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    let outcome = (|| {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path)
    })();
    if outcome.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    outcome
}

const COMPANION_SIZE: Vec2 = Vec2::new(980.0, 720.0);
const COMPANION_MIN_SIZE: Vec2 = Vec2::new(430.0, 480.0);
const COMPANION_TITLE: &str = "Phorminx · Live companion";

fn companion_viewport(geometry: Option<MainWindowGeometry>) -> egui::ViewportBuilder {
    let geometry = geometry.unwrap_or(MainWindowGeometry {
        position: None,
        size: COMPANION_SIZE,
        maximized: false,
    });
    let mut builder = egui::ViewportBuilder::default()
        .with_title(COMPANION_TITLE)
        .with_inner_size(geometry.size)
        .with_min_inner_size(COMPANION_MIN_SIZE)
        .with_resizable(true)
        .with_decorations(true)
        .with_close_button(true)
        .with_minimize_button(true)
        .with_maximize_button(true)
        .with_taskbar(true)
        .with_window_level(egui::WindowLevel::Normal)
        .with_maximized(geometry.maximized);
    if let Some(position) = geometry.position {
        builder = builder.with_position(position);
    }
    builder
}

impl Drop for ProductShellApp {
    fn drop(&mut self) {
        // Also cover unexpected window/renderer exit, not just the close button.
        let _ = phorminx_windows::set_global_shortcut_capture(false);
        self.persist_window_placements();
    }
}

impl ProductShellApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        bridge: UiBridge,
        readiness: UiReadinessSnapshot,
        snapshot: UiSnapshot,
        route: UiRoute,
        runtime_status: UiRuntimeStatus,
        controls: Receiver<ProductShellControl>,
        events: Sender<ProductShellEvent>,
        readiness_rx: Receiver<UiReadinessSnapshot>,
        store: SettingsStore,
        loaded_whisper: Option<WhisperReadiness>,
        history_loader: HistoryLoader,
        library_search: Option<LibrarySearchWorker>,
        setup_center: Option<SetupCenter>,
        setup_features: SetupFeatures,
        readiness_started: bool,
        initially_visible: bool,
    ) -> Self {
        let window_geometry_path = store.resolve_asset_path(Path::new("window-geometry.json"));
        let placements = load_window_placements(&window_geometry_path);
        let mut setup = setup_center
            .as_ref()
            .map(|center| center.snapshot(&readiness))
            .unwrap_or_else(unavailable_setup_snapshot);
        setup_features.enrich(&mut setup);
        let mut app = Self {
            vosk_models: crate::vosk_models::VoskModels::default(),
            updates: crate::update_center::UpdateCenter::new(
                store.resolve_asset_path(std::path::Path::new("updates")),
            ),
            feedback: crate::feedback::FeedbackPanel::default(),
            shell: PhorminxUi::new(map_snapshot_with_setup(snapshot, route, None, Some(setup))),
            bridge,
            readiness,
            route,
            runtime_status,
            controls,
            events,
            readiness_rx,
            readiness_in_flight: readiness_started,
            readiness_refresh_pending: false,
            store,
            loaded_whisper,
            notice: None,
            download_active: false,
            quitting: false,
            quit_pending: false,
            history_loader,
            library_search,
            library: LibrarySnapshot::default(),
            library_generation: 0,
            library_selected_history: None,
            setup_center,
            setup_features,
            window_visible: initially_visible,
            meeting_workspace: None,
            meeting_snapshot: Default::default(),
            companion_open: false,
            companion_hide_requested: false,
            root_companion: false,
            main_window_geometry: None,
            main_window_resting: placements.main,
            companion_window_geometry: placements.companion,
            window_geometry_path,
            root_position_check_pending: true,
            child_position_check_pending: true,
        };
        app.configure_library();
        app.refresh();
        if !readiness_started {
            app.set_error("Local readiness inspection could not start.".to_owned());
            app.refresh();
        }
        if route == UiRoute::History && initially_visible {
            app.ensure_history_detail();
        }
        app
    }

    /// eframe 0.36 runs only `logic` when a hidden root has no visible child.
    /// In that state a child created in `ui` would never bootstrap. Present the
    /// existing native root as the companion instead; no main-window flash and
    /// no unsupported UI calls inside egui's logic-only pass are needed.
    fn open_companion(&mut self, ctx: &egui::Context) {
        self.child_position_check_pending = true;
        if self.root_companion {
            self.root_position_check_pending = true;
        }
        self.companion_hide_requested = false;
        self.companion_open = true;
        let child_id = egui::ViewportId::from_hash_of("phorminx-meeting-companion");
        let corrected = self.repair_saved_companion_geometry(
            ctx.input(|input| input.viewport().native_pixels_per_point)
                .unwrap_or_else(system_pixels_per_point),
        );
        let needs_bootstrap = ctx.input(|i| {
            // Occlusion is not a hidden window. A minimized companion can be
            // restored directly, so do not turn the root into a second one.
            let child_exists = i.raw.viewports.contains_key(&child_id);
            (!self.window_visible || i.viewport().minimized == Some(true)) && !child_exists
        });
        if needs_bootstrap && !self.root_companion {
            if self.window_visible {
                let viewport = ctx.input(|input| input.viewport().clone());
                self.remember_main_geometry(&viewport);
            }
            self.main_window_geometry = Some(self.main_window_resting);
            self.root_companion = true;
            self.window_visible = true;
            self.root_position_check_pending = true;
            let geometry = self
                .companion_window_geometry
                .unwrap_or(MainWindowGeometry {
                    position: None,
                    size: COMPANION_SIZE,
                    maximized: false,
                });
            ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
            ctx.send_viewport_cmd(ViewportCommand::Resizable(true));
            ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(COMPANION_MIN_SIZE));
            ctx.send_viewport_cmd(ViewportCommand::InnerSize(geometry.size));
            if let Some(position) = geometry.position {
                ctx.send_viewport_cmd(ViewportCommand::OuterPosition(position));
            }
            ctx.send_viewport_cmd(ViewportCommand::Title(COMPANION_TITLE.into()));
            ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
            ctx.send_viewport_cmd(ViewportCommand::Maximized(geometry.maximized));
        }
        if !needs_bootstrap && let Some(geometry) = corrected {
            let target = if self.root_companion {
                egui::ViewportId::ROOT
            } else {
                child_id
            };
            ctx.send_viewport_cmd_to(target, ViewportCommand::Maximized(false));
            ctx.send_viewport_cmd_to(target, ViewportCommand::InnerSize(geometry.size));
            ctx.send_viewport_cmd_to(
                target,
                ViewportCommand::OuterPosition(geometry.position.unwrap()),
            );
            ctx.send_viewport_cmd_to(target, ViewportCommand::Maximized(geometry.maximized));
        }
        let viewport = if self.root_companion {
            egui::ViewportId::ROOT
        } else {
            egui::ViewportId::from_hash_of("phorminx-meeting-companion")
        };
        ctx.send_viewport_cmd_to(viewport, ViewportCommand::Visible(true));
        ctx.send_viewport_cmd_to(viewport, ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd_to(viewport, ViewportCommand::Focus);
    }

    /// Leave companion_open intact: opening the full app migrates an active root
    /// companion to the ordinary child viewport on the next rendered frame.
    fn restore_main_window(&mut self, ctx: &egui::Context) {
        if !self.root_companion {
            return;
        }
        self.root_companion = false;
        self.root_position_check_pending = true;
        self.child_position_check_pending = true;
        let geometry = self
            .main_window_geometry
            .take()
            .unwrap_or(self.main_window_resting);
        ctx.send_viewport_cmd(ViewportCommand::Title("Phorminx".into()));
        ctx.send_viewport_cmd(ViewportCommand::Decorations(true));
        ctx.send_viewport_cmd(ViewportCommand::WindowLevel(egui::WindowLevel::Normal));
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(Vec2::new(900.0, 620.0)));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(geometry.size));
        if let Some(position) = geometry.position {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(position));
        }
        ctx.send_viewport_cmd(ViewportCommand::Maximized(geometry.maximized));
    }

    /// Preserve the companion's normal bounds while maximized so restoring the
    /// window later still gives it a useful size. Persisted bounds are checked
    /// against the current monitor work areas before they are used again.
    fn remember_companion_geometry(&mut self, viewport: &egui::ViewportInfo) {
        if viewport.minimized == Some(true) {
            return;
        }
        let mut geometry = self
            .companion_window_geometry
            .unwrap_or(MainWindowGeometry {
                position: None,
                size: COMPANION_SIZE,
                maximized: false,
            });
        geometry.maximized = viewport.maximized.unwrap_or(false);
        if !geometry.maximized {
            if let Some(size) = viewport.inner_rect.map(|rect| rect.size())
                && size.x.is_finite()
                && size.y.is_finite()
                && size.x >= COMPANION_MIN_SIZE.x
                && size.y >= COMPANION_MIN_SIZE.y
            {
                geometry.size = size;
            }
            if let Some(position) = viewport.outer_rect.map(|rect| rect.min)
                && position.x.is_finite()
                && position.y.is_finite()
            {
                geometry.position = Some(position);
            }
        }
        self.companion_window_geometry = Some(geometry);
    }

    fn remember_main_geometry(&mut self, viewport: &egui::ViewportInfo) {
        if viewport.minimized == Some(true) {
            return;
        }
        let mut geometry = self.main_window_resting;
        geometry.maximized = viewport.maximized.unwrap_or(false);
        if !geometry.maximized {
            if let Some(size) = viewport.inner_rect.map(|rect| rect.size())
                && size.x.is_finite()
                && size.y.is_finite()
                && size.x >= 900.0
                && size.y >= 620.0
            {
                geometry.size = size;
            }
            if let Some(position) = viewport.outer_rect.map(|rect| rect.min)
                && position.x.is_finite()
                && position.y.is_finite()
            {
                geometry.position = Some(position);
            }
        }
        self.main_window_resting = geometry;
    }

    fn repair_saved_companion_geometry(
        &mut self,
        pixels_per_point: f32,
    ) -> Option<MainWindowGeometry> {
        let geometry = self.companion_window_geometry?;
        let areas = current_monitor_work_areas(pixels_per_point);
        let corrected = relocate_offscreen_geometry(geometry, COMPANION_MIN_SIZE, &areas)?;
        self.companion_window_geometry = Some(corrected);
        self.persist_window_placements();
        Some(corrected)
    }

    /// Verify the actual native placement once the viewport exists. This
    /// catches DPI changes that cannot be known when loading saved geometry.
    fn check_native_window_placement(
        &mut self,
        ctx: &egui::Context,
        viewport: &egui::ViewportInfo,
        companion: bool,
        root: bool,
    ) -> bool {
        let pending = if root {
            &mut self.root_position_check_pending
        } else {
            &mut self.child_position_check_pending
        };
        if !*pending || viewport.minimized == Some(true) {
            return false;
        }
        let Some(outer) = viewport.outer_rect else {
            return false;
        };
        let areas = current_monitor_work_areas(
            viewport
                .native_pixels_per_point
                .unwrap_or_else(system_pixels_per_point),
        );
        if areas.is_empty() {
            return false;
        }
        *pending = false;
        let stored = if companion {
            self.companion_window_geometry
                .unwrap_or(MainWindowGeometry {
                    position: None,
                    size: COMPANION_SIZE,
                    maximized: false,
                })
        } else {
            self.main_window_resting
        };
        let native = MainWindowGeometry {
            position: Some(outer.min),
            size: if viewport.maximized == Some(true) {
                stored.size
            } else {
                viewport.inner_rect.map_or(stored.size, |rect| rect.size())
            },
            maximized: viewport.maximized.unwrap_or(stored.maximized),
        };
        let min_size = if companion {
            COMPANION_MIN_SIZE
        } else {
            Vec2::new(900.0, 620.0)
        };
        let Some(corrected) = relocate_offscreen_geometry(native, min_size, &areas) else {
            return false;
        };
        if native.maximized {
            ctx.send_viewport_cmd(ViewportCommand::Maximized(false));
        }
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(corrected.size));
        ctx.send_viewport_cmd(ViewportCommand::OuterPosition(corrected.position.unwrap()));
        if native.maximized {
            ctx.send_viewport_cmd(ViewportCommand::Maximized(true));
        }
        if companion {
            self.companion_window_geometry = Some(corrected);
        } else {
            self.main_window_resting = corrected;
        }
        self.persist_window_placements();
        true
    }

    fn persist_window_placements(&self) {
        let _ = save_window_placements(
            &self.window_geometry_path,
            WindowPlacements {
                main: self.main_window_resting,
                companion: self.companion_window_geometry,
            },
        );
    }

    fn close_root_companion(&mut self, ctx: &egui::Context) {
        if self.root_companion {
            let viewport = ctx.input(|input| input.viewport().clone());
            if viewport.title.as_deref() == Some(COMPANION_TITLE) {
                self.remember_companion_geometry(&viewport);
            }
            // Hide before resizing so closing the compact window cannot flash
            // the full control panel. Recording deliberately remains untouched.
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            self.companion_open = false;
            self.restore_main_window(ctx);
            self.window_visible = false;
            self.persist_window_placements();
        }
    }

    /// Presentation-only hide: never dispatch Stop, CancelActionCapture, or any
    /// other workspace command. Root bootstrap restores main chrome while hidden.
    fn apply_companion_hide(&mut self, ctx: &egui::Context) {
        if !std::mem::take(&mut self.companion_hide_requested) {
            return;
        }
        if self.root_companion {
            self.close_root_companion(ctx);
        } else {
            self.companion_open = false;
            self.persist_window_placements();
            ctx.send_viewport_cmd_to(
                egui::ViewportId::from_hash_of("phorminx-meeting-companion"),
                ViewportCommand::Visible(false),
            );
        }
    }

    fn refresh(&mut self) {
        match self.bridge.snapshot(
            self.runtime_status,
            self.readiness.clone(),
            DEFAULT_HISTORY_LIMIT,
        ) {
            Ok(mut snapshot) => {
                if let Some(id) = self.library_selected_history
                    && !snapshot.history.iter().any(|item| item.id == id)
                {
                    if let Ok(Some(item)) = self.bridge.history_summary(id) {
                        snapshot.history.push(item);
                    } else {
                        self.library_selected_history = None;
                    }
                }
                let mut setup = self
                    .setup_center
                    .as_ref()
                    .map(|center| center.snapshot(&self.readiness))
                    .unwrap_or_else(unavailable_setup_snapshot);
                self.setup_features.enrich(&mut setup);
                let mut mapped =
                    map_snapshot_with_setup(snapshot, self.route, self.notice.clone(), Some(setup));
                mapped.library = self.library.clone();
                mapped.workspace = self.meeting_snapshot.clone();
                mapped.workspace.available_models = self
                    .readiness
                    .ollama
                    .models
                    .iter()
                    .map(|model| model.name.clone())
                    .collect();
                self.shell.apply_snapshot(mapped);
            }
            Err(error) => self.set_error(error.to_string()),
        }
    }

    fn set_error(&mut self, message: String) {
        self.notice = Some(InlineNotice {
            kind: NoticeKind::Error,
            title: "The instrument needs attention".to_owned(),
            detail: message,
            action: None,
        });
    }

    fn ensure_meeting_workspace(&mut self) {
        if self.meeting_workspace.is_none() {
            match crate::meeting_workspace::MeetingWorkspace::start(self.store.clone()) {
                Ok(worker) => self.meeting_workspace = Some(worker),
                Err(message) => self.set_error(message),
            }
        }
    }

    fn configure_library(&mut self) {
        let settings = self.bridge.settings();
        let selected = settings.search.embedding_model.clone();
        let identity = selected.as_ref().and_then(|name| {
            self.readiness
                .ollama
                .models
                .iter()
                .find(|model| &model.name == name)
                .and_then(|model| {
                    model
                        .digest
                        .as_ref()
                        .map(|digest| embedding_identity(name, digest))
                })
        });
        self.library.index.selected_model = selected.clone();
        self.library.index.models = self
            .readiness
            .ollama
            .models
            .iter()
            .filter(|model| !model.name.to_ascii_lowercase().contains("cloud"))
            .map(|model| LibraryEmbeddingModel {
                name: model.name.clone(),
                detail: "Installed locally; embedding capability is checked before use.".into(),
                available: model.digest.is_some(),
            })
            .collect();
        if let Some(worker) = &self.library_search {
            let changed = worker.handle().configure(LibrarySearchConfig {
                model: selected.clone(),
                model_identity: identity,
                history_enabled: settings.privacy.history_retention != HistoryRetention::Disabled,
            });
            worker
                .handle()
                .set_paused(library_runtime_busy(self.runtime_status));
            if changed && !self.library.query.is_empty() {
                self.library_generation = self.library_generation.wrapping_add(1).max(1);
                self.library.results.clear();
                self.library.status = LibrarySearchStatus::Searching;
                worker.handle().search(
                    self.library_generation,
                    self.library.query.clone(),
                    self.library.mode == LibrarySearchMode::Semantic,
                );
            }
        } else {
            self.library.index.state = LibraryIndexState::Error;
            self.library.index.detail =
                "The background search service could not start. Dictation remains available."
                    .into();
        }
        if settings.privacy.history_retention == HistoryRetention::Disabled {
            self.clear_library_search();
            self.library.index.state = LibraryIndexState::Disabled;
            self.library.index.detail = "History is off. No dictations are indexed.".into();
        } else if selected.is_none() {
            self.library.index.state = LibraryIndexState::Disabled;
            self.library.index.detail =
                "Exact-word search is ready. Choose a local embedding model to search by meaning."
                    .into();
        }
    }

    fn search_library(&mut self, query: String, mode: LibrarySearchMode) {
        self.library_generation = self.library_generation.wrapping_add(1).max(1);
        self.library.query = normalize_library_query(&query);
        self.library.mode = mode;
        self.library.results.clear();
        self.library_selected_history = None;
        self.library.detail = None;
        self.library.status = if self.library.query.is_empty() {
            LibrarySearchStatus::Idle
        } else {
            LibrarySearchStatus::Searching
        };
        if let Some(worker) = &self.library_search {
            worker.handle().search(
                self.library_generation,
                self.library.query.clone(),
                mode == LibrarySearchMode::Semantic,
            );
        } else {
            self.library.status = LibrarySearchStatus::Unavailable;
            self.library.detail = Some("The background search service is unavailable. Your saved dictations remain accessible below.".into());
        }
    }

    fn clear_library_search(&mut self) {
        self.search_library(String::new(), LibrarySearchMode::Keyword);
    }

    fn invalidate_library_sources(&mut self) {
        let query = self.library.query.clone();
        let mode = self.library.mode;
        self.history_loader.invalidate();
        self.shell.clear_history_detail();
        self.search_library(query, mode);
        self.refresh();
    }

    fn apply_library_update(&mut self, update: LibrarySearchUpdate) {
        if self.bridge.settings().privacy.history_retention == HistoryRetention::Disabled {
            return;
        }
        if update.generation == 0
            && let Some(identity) = update.stats.model_identity.as_deref()
        {
            let Some(selected) = self.bridge.settings().search.embedding_model.as_deref() else {
                return;
            };
            let expected = self
                .readiness
                .ollama
                .models
                .iter()
                .find(|model| model.name == selected)
                .and_then(|model| model.digest.as_deref())
                .map(|digest| embedding_identity(selected, digest));
            if !identity.starts_with(&format!("{selected}@"))
                || expected
                    .as_deref()
                    .is_some_and(|expected| expected != identity)
            {
                return;
            }
        }
        // Query generations are separate from progress updates, so an idle
        // indexing tick cannot replace an explicit search or resurrect old hits.
        if update.generation != 0
            && (update.generation != self.library_generation || update.query != self.library.query)
        {
            return;
        }
        self.library.index.indexed_passages = update.stats.indexed_passages;
        self.library.index.total_passages =
            (update.stats.pending_documents == 0).then_some(update.stats.indexed_passages);
        self.library.index.state = if self.library.index.selected_model.is_none() {
            LibraryIndexState::Disabled
        } else if update.failed {
            LibraryIndexState::Error
        } else if !update.semantic_available && update.generation == 0 {
            LibraryIndexState::MissingModel
        } else if update.stats.pending_documents > 0 {
            LibraryIndexState::Building
        } else {
            LibraryIndexState::Ready
        };
        if update.generation == 0 {
            self.library.index.detail = update.status;
        } else {
            self.library.status = if update.failed {
                LibrarySearchStatus::Error
            } else if update.query.is_empty() {
                LibrarySearchStatus::Idle
            } else {
                LibrarySearchStatus::Ready
            };
            self.library.detail = Some(update.status);
            self.library.results = update
                .hits
                .into_iter()
                .enumerate()
                .map(|(index, hit)| phorminx_ui::LibrarySearchHit {
                    history_id: hit.history_id,
                    passage_id: format!("{}:{}", hit.start_char, hit.end_char),
                    time: format_timestamp(hit.created_at_ms),
                    application: "Saved dictation".into(),
                    excerpt: hit.passage,
                    rank: index + 1,
                })
                .collect();
        }
        self.refresh();
    }

    // Missing recognition assets must not prevent their own installation.
    // Capture readiness is stricter than eligibility for idle maintenance.
    fn maintenance_idle(&self) -> bool {
        !library_runtime_busy(self.runtime_status)
            && !self.feedback.is_busy()
            && self.meeting_snapshot.capture == phorminx_ui::workspace::CaptureState::Idle
    }

    fn apply_validated_model(&mut self) {
        if self.maintenance_idle()
            && let Some(proof) = self.vosk_models.take_validated()
        {
            self.execute(UiCommand::ActivateVerifiedVosk(proof));
        }
    }

    fn setup_mutation_active(&self) -> bool {
        self.vosk_models.busy()
            || self.feedback.is_busy()
            || self.setup_center.as_ref().is_some_and(|center| {
                matches!(
                    center.snapshot(&self.readiness).stage,
                    SetupStage::AwaitingConsent | SetupStage::Working | SetupStage::Benchmarking
                )
            })
    }

    fn ensure_history_detail(&mut self) {
        if !self.window_visible {
            return;
        }
        let Some((id, variant)) = self.shell.history_selection() else {
            return;
        };
        if !self.shell.history_detail_loaded(id, variant) && !self.history_loader.has_current() {
            self.request_history_detail(id, variant);
        }
    }

    fn request_history_detail(&mut self, id: i64, variant: HistoryVariant) {
        self.shell.clear_history_detail();
        if let Err(error) = self.history_loader.request(HistoryLoadKey {
            id,
            variant,
            intent: HistoryLoadIntent::Detail,
        }) {
            self.set_error(error);
            self.refresh();
        }
    }

    fn request_history_copy(&mut self, id: i64, variant: HistoryVariant) {
        if let Err(error) = self.history_loader.request(HistoryLoadKey {
            id,
            variant,
            intent: HistoryLoadIntent::Copy,
        }) {
            self.set_error(error);
            self.refresh();
        }
    }

    fn apply_history_result(&mut self, result: HistoryLoadResult, ctx: &egui::Context) {
        let selection = self.shell.history_selection();
        if !history_result_is_current(self.route, selection, result.key) {
            return;
        }
        match result.value {
            Ok(Some(text)) => match result.key.intent {
                HistoryLoadIntent::Detail => {
                    if !self
                        .shell
                        .set_history_detail(result.key.id, result.key.variant, text)
                    {
                        self.history_item_missing();
                    }
                }
                HistoryLoadIntent::Copy => {
                    ctx.copy_text(text);
                    self.notice = Some(InlineNotice {
                        kind: NoticeKind::Information,
                        title: "Copied.".to_owned(),
                        detail: "The selected transcript text is on the clipboard.".to_owned(),
                        action: None,
                    });
                    self.refresh();
                    self.ensure_history_detail();
                }
            },
            Ok(None) => self.history_item_missing(),
            Err(error) => {
                self.set_error(error);
                self.refresh();
            }
        }
    }

    fn history_item_missing(&mut self) {
        self.clear_library_search();
        self.history_loader.invalidate();
        self.shell.clear_history_detail();
        self.notice = Some(InlineNotice {
            kind: NoticeKind::Information,
            title: "History changed.".to_owned(),
            detail: "That retained dictation or text variant is no longer available.".to_owned(),
            action: None,
        });
        self.refresh();
        if self.route == UiRoute::History {
            self.ensure_history_detail();
        }
    }

    fn execute(&mut self, command: UiCommand) -> bool {
        if self.setup_mutation_active()
            && matches!(
                &command,
                UiCommand::SaveSettings(_) | UiCommand::ActivateVerifiedVosk(_)
            )
        {
            self.set_error(
                "Finish feedback or model/setup work before changing runtime settings.".into(),
            );
            return false;
        }
        let history_changes = matches!(&command, UiCommand::ClearHistory)
            || matches!(&command, UiCommand::SaveSettings(candidate)
                if candidate.privacy != self.bridge.settings().privacy);
        match self.bridge.execute(command, &self.readiness, now_ms()) {
            Ok(outcome) => {
                if history_changes {
                    self.clear_library_search();
                    self.history_loader.invalidate();
                    self.shell.clear_history_detail();
                }
                self.notice = None;
                for effect in outcome.effects.into_iter().rev() {
                    let event = match effect {
                        UiEffect::ReloadRuntime => {
                            ProductShellEvent::RuntimeReloadRequested(outcome.mutation.clone())
                        }
                        UiEffect::ApplyLaunchAtLogin(enabled) => {
                            ProductShellEvent::ApplyLaunchAtLogin(enabled)
                        }
                    };
                    let _ = self.events.send(event);
                }
                self.configure_library();
                if let Some(worker) = &self.library_search {
                    worker.handle().refresh();
                }
                if matches!(outcome.mutation, UiMutation::SettingsSaved) {
                    // The resident recognizer still represents the old saved
                    // configuration until the requested restart completes.
                    self.loaded_whisper = None;
                    self.readiness =
                        UiReadinessSnapshot::checking(self.bridge.settings(), &self.store);
                    self.request_readiness(AUTOMATIC_REFRESH_VOSK_PROBE);
                }
                self.refresh();
                if self.route == UiRoute::History {
                    self.ensure_history_detail();
                }
                true
            }
            Err(error) => {
                self.set_error(error.to_string());
                self.refresh();
                false
            }
        }
    }

    fn request_readiness(&mut self, vosk_probe: UiVoskProbe) {
        if self.readiness_in_flight {
            self.readiness_refresh_pending = true;
            return;
        }
        self.readiness_in_flight = true;
        let (sender, receiver) = mpsc::sync_channel(1);
        self.readiness_rx = receiver;
        if !probe_readiness(
            self.bridge.settings().clone(),
            self.store.clone(),
            self.loaded_whisper.clone(),
            vosk_probe,
            sender,
        ) {
            self.readiness_in_flight = false;
            self.set_error("Local readiness inspection could not start.".to_owned());
        }
    }

    fn handle_shell_event(&mut self, event: ShellEvent) {
        match event {
            ShellEvent::OpenVoskModels => self.vosk_models.open = true,
            ShellEvent::OpenSoftwareUpdates => self.updates.open = true,
            ShellEvent::Workspace(event) => {
                if matches!(event, phorminx_ui::workspace::WorkspaceEvent::HideCompanion) {
                    self.companion_hide_requested = true;
                    return;
                }
                if matches!(event, phorminx_ui::workspace::WorkspaceEvent::OpenCompanion) {
                    if !self.companion_open {
                        self.child_position_check_pending = true;
                    }
                    self.companion_open = true;
                    return;
                }
                if matches!(
                    event,
                    phorminx_ui::workspace::WorkspaceEvent::TriggerAction(_)
                ) {
                    if !self.companion_open {
                        self.child_position_check_pending = true;
                    }
                    self.companion_open = true;
                }
                if matches!(
                    event,
                    phorminx_ui::workspace::WorkspaceEvent::DeleteSelected {
                        dictations: true,
                        ..
                    }
                ) {
                    self.clear_library_search();
                    self.history_loader.invalidate();
                    self.shell.clear_history_detail();
                }
                self.ensure_meeting_workspace();
                if let Some(worker) = &self.meeting_workspace
                    && let Err(message) = worker.send(event)
                {
                    self.set_error(message);
                    self.refresh();
                }
            }
            ShellEvent::SearchLibrary { query, mode } => {
                self.search_library(query, mode);
                self.refresh();
            }
            ShellEvent::ClearLibrarySearch => {
                self.clear_library_search();
                self.refresh();
            }
            ShellEvent::SelectLibraryPassage {
                history_id,
                passage_id,
            } => {
                if let Some(hit) = self
                    .library
                    .results
                    .iter()
                    .find(|hit| hit.history_id == history_id && hit.passage_id == passage_id)
                {
                    let start = hit
                        .passage_id
                        .split(':')
                        .next()
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0);
                    self.library_selected_history = Some(history_id);
                    self.history_loader.invalidate();
                    self.refresh();
                    self.shell.select_history_passage(history_id, start);
                    self.ensure_history_detail();
                }
            }
            ShellEvent::SelectEmbeddingModel(model) => {
                let mut settings = self.bridge.settings().clone();
                settings.search.embedding_model = optional(model.trim().to_owned());
                self.clear_library_search();
                self.execute(UiCommand::SaveSettings(settings));
                self.refresh();
            }
            ShellEvent::RebuildLibraryIndex => {
                self.clear_library_search();
                if let Some(worker) = &self.library_search {
                    worker.handle().rebuild();
                }
                self.refresh();
            }
            ShellEvent::ShortcutCapture(active) => {
                if phorminx_windows::set_global_shortcut_capture(active).is_err() {
                    self.set_error(
                        "Shortcut capture is unavailable. Your existing shortcut is unchanged."
                            .into(),
                    );
                }
                let _ = self.events.send(ProductShellEvent::ShortcutCapture(active));
            }
            ShellEvent::Navigate(route) => {
                let destination = unmap_route(route);
                if self.route == UiRoute::Setup && destination != UiRoute::Setup {
                    self.setup_features.deactivate();
                } else if self.route != UiRoute::Setup && destination == UiRoute::Setup {
                    self.setup_features.activate(self.bridge.settings());
                }
                self.route = destination;
                if matches!(self.route, UiRoute::Meetings | UiRoute::Actions) {
                    self.ensure_meeting_workspace();
                }
                if self.route != UiRoute::History {
                    self.history_loader.invalidate();
                    self.shell.clear_history_detail();
                }
                self.refresh();
                if self.route == UiRoute::History {
                    self.ensure_history_detail();
                }
            }
            ShellEvent::TestDictation => {
                let _ = self.events.send(ProductShellEvent::TestDictation);
            }
            ShellEvent::CopyHistory { id, variant } => {
                self.request_history_copy(id, variant);
            }
            ShellEvent::ClearHistory => {
                self.clear_library_search();
                self.history_loader.invalidate();
                self.shell.clear_history_detail();
                self.execute(UiCommand::ClearHistory);
            }
            ShellEvent::DiscardInterrupted(session) => {
                if let Err(error) = self.bridge.discard_interrupted(&session) {
                    self.set_error(error.to_string());
                }
                self.refresh();
            }
            ShellEvent::CopyInterrupted(session) => {
                match self.bridge.interrupted_text(&session) {
                    Ok(Some(text)) => {
                        match phorminx_windows::copy_and_maybe_paste(None, &text) {
                            Ok(_) => { self.notice = Some(InlineNotice { kind: NoticeKind::Information, title: "Copied.".into(), detail: "Interrupted text is on the clipboard. The saved copy remains until discarded.".into(), action: None }); },
                            Err(_) => self.set_error("The clipboard could not be updated. Your recovery text is still saved.".to_owned()),
                        }
                    },
                    Ok(None) => self.set_error("This interrupted dictation is no longer available.".to_owned()),
                    Err(_) => self.set_error("This text cannot be decrypted by this Windows account. You can discard it.".to_owned()),
                }
                self.refresh();
            }
            ShellEvent::SaveLexicon(draft) => {
                if self.execute(UiCommand::SaveLexicon(UiLexiconDraft {
                    id: draft.id,
                    canonical: draft.written,
                    alias: draft.spoken,
                    language: optional(draft.language),
                    app_executable: optional(draft.scope),
                    case_policy: unmap_case_policy(draft.case_policy),
                    enabled: draft.enabled,
                })) {
                    self.shell.close_lexicon_editor();
                }
            }
            ShellEvent::DeleteLexicon(id) => {
                self.execute(UiCommand::DeleteLexicon(id));
            }
            ShellEvent::SaveProfile(draft) => {
                let original = draft.original_executable.clone();
                if self.execute(UiCommand::SaveProfile(UiProfileDraft {
                    original_executable: original,
                    executable: draft.executable,
                    formatting_style: map_profile_formatting(draft.formatting),
                    custom_instructions: optional(draft.custom_instruction),
                    language: optional(draft.language),
                    insertion_preference: map_profile_insertion(draft.insertion),
                    deny: draft.blocked,
                })) {
                    self.shell.close_profile_editor();
                }
            }
            ShellEvent::RemoveProfile(executable) => {
                self.execute(UiCommand::DeleteProfile(executable));
            }
            ShellEvent::VerifyModels => {
                self.readiness = UiReadinessSnapshot::checking(self.bridge.settings(), &self.store);
                self.request_readiness(UiVoskProbe::FullValidation);
                self.refresh();
            }
            ShellEvent::RefreshSetup => {
                if self.vosk_models.busy() || self.feedback.is_busy() {
                    self.set_error("Finish or cancel model acquisition/validation and feedback before recovering setup transactions.".into());
                    return;
                }
                if let Some(message) = self
                    .setup_center
                    .as_mut()
                    .and_then(|center| center.retry_recovery().err())
                {
                    self.set_error(message.to_owned());
                    self.refresh();
                    return;
                }
                self.readiness = UiReadinessSnapshot::checking(self.bridge.settings(), &self.store);
                self.request_readiness(UiVoskProbe::FullValidation);
                self.setup_features.refresh_local_features();
                self.refresh();
            }
            ShellEvent::StartSetupAction(id) | ShellEvent::RetrySetupAction(id) => {
                if self.setup_features.mutation_conflict()
                    || self.vosk_models.busy()
                    || self.feedback.is_busy()
                {
                    self.set_error("Finish or cancel calibration, measurement, or model acquisition before changing setup assets.".to_owned());
                    self.refresh();
                    return;
                }
                let result = self
                    .setup_center
                    .as_mut()
                    .ok_or("Setup and repair are unavailable in this session.")
                    .and_then(|center| center.start(&id));
                if let Err(message) = result {
                    self.set_error(message.to_owned());
                }
                self.refresh();
            }
            ShellEvent::CancelSetupAction(id) => {
                let result = self
                    .setup_center
                    .as_mut()
                    .ok_or("Setup and repair are unavailable in this session.")
                    .and_then(|center| center.cancel(&id));
                if let Err(message) = result {
                    self.set_error(message.to_owned());
                }
                self.refresh();
            }
            ShellEvent::NoticeAction if self.download_active => {
                let _ = self
                    .events
                    .send(ProductShellEvent::CancelWhisperModelDownload);
            }
            ShellEvent::NoticeAction => {
                self.readiness = UiReadinessSnapshot::checking(self.bridge.settings(), &self.store);
                self.request_readiness(UiVoskProbe::FullValidation);
                self.refresh();
            }
            ShellEvent::ChangeWhisperModel(variant) => {
                if variant != ShellAccurateModel::Custom {
                    let _ = self.events.send(ProductShellEvent::ChangeWhisperModel(
                        unmap_accurate_model(variant),
                    ));
                }
            }
            ShellEvent::InstallVerifiedVoskAssets => {
                let _ = self
                    .events
                    .send(ProductShellEvent::InstallVerifiedVoskAssets);
            }
            ShellEvent::SelectOllamaModel(model) => {
                let mut settings = self.bridge.settings().clone();
                settings.formatting.ollama_model = Some(model);
                settings.formatting.ollama_model_identity = None;
                self.execute(UiCommand::SaveSettings(settings));
            }
            ShellEvent::InspectOllama => {
                self.setup_features.inspect_ollama();
                self.refresh();
            }
            ShellEvent::OpenOfficialOllamaDownload => {
                self.setup_features.open_official_ollama_page();
                self.refresh();
            }
            ShellEvent::PullCuratedOllamaModel(id) => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before acquiring an Ollama model."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.pull_ollama_model(&id);
                self.refresh();
            }
            ShellEvent::CancelOllamaPull => {
                self.setup_features.cancel_ollama_pull();
                self.refresh();
            }
            ShellEvent::ActivateCuratedOllamaModel(id) => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before changing the runtime model."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.activate_ollama_model(&id);
                self.refresh();
            }
            ShellEvent::SelectBenchmarkCandidate(id) => {
                self.setup_features.select_benchmark_candidate(&id);
                self.refresh();
            }
            ShellEvent::SetPerformancePreference(preference) => {
                self.setup_features.set_preference(preference);
                self.refresh();
            }
            ShellEvent::StartCalibrationCapture(id) => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before opening the calibration microphone."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features
                    .start_capture(&id, self.bridge.settings().recognition.microphone.clone());
                self.refresh();
            }
            ShellEvent::StopCalibrationCapture(id) => {
                self.setup_features.stop_capture(&id);
                self.refresh();
            }
            ShellEvent::DiscardCalibrationCapture(id) => {
                self.setup_features.discard_capture(&id);
                self.refresh();
            }
            ShellEvent::ResetPerformanceCalibration => {
                self.setup_features.reset_performance_calibration();
                self.refresh();
            }
            ShellEvent::StartPerformanceBenchmark => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before measuring performance.".to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.start_benchmark();
                self.refresh();
            }
            ShellEvent::CancelPerformanceBenchmark => {
                self.setup_features.cancel_benchmark();
                self.refresh();
            }
            ShellEvent::ApplyPerformanceRecommendation(id) => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before applying a recommendation."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.apply_recommendation(&id);
                self.refresh();
            }
            ShellEvent::RevertPerformanceRecommendation => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before reverting a recommendation."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.revert_recommendation();
                self.refresh();
            }
            ShellEvent::DiscardPerformanceRollback => {
                if self.setup_mutation_active() {
                    self.set_error(
                        "Finish the active setup repair before discarding rollback state."
                            .to_owned(),
                    );
                    self.refresh();
                    return;
                }
                self.setup_features.discard_persisted_rollback();
                self.refresh();
            }
            ShellEvent::SaveSettings(form) => {
                let settings = apply_settings_snapshot(self.bridge.settings(), &form);
                self.execute(UiCommand::SaveSettings(settings));
            }
            ShellEvent::DismissNotice => {
                self.notice = None;
                self.refresh();
            }
            ShellEvent::SelectHistory(id) => {
                self.shell.select_history(id);
                if let Some((selected_id, variant)) = self.shell.history_selection() {
                    self.request_history_detail(selected_id, variant);
                }
            }
            ShellEvent::SelectHistoryVariant { id, variant } => {
                self.request_history_detail(id, variant);
            }
            ShellEvent::NewLexiconEntry
            | ShellEvent::EditLexicon(_)
            | ShellEvent::NewProfile
            | ShellEvent::EditProfile(_)
            | ShellEvent::ApplySetupRecommendation(_) => {}
            ShellEvent::CancelLexiconEdit => self.shell.close_lexicon_editor(),
            ShellEvent::CancelProfileEdit => self.shell.close_profile_editor(),
        }
    }
}

fn history_result_is_current(
    route: UiRoute,
    selection: Option<(i64, HistoryVariant)>,
    key: HistoryLoadKey,
) -> bool {
    if route != UiRoute::History {
        return false;
    }
    match key.intent {
        HistoryLoadIntent::Detail => selection == Some((key.id, key.variant)),
        HistoryLoadIntent::Copy => selection.is_some_and(|(id, _)| id == key.id),
    }
}

fn resolve_theme(
    preference: StoredAppearance,
    system_theme: Option<egui::Theme>,
    appearance: SystemAppearance,
) -> ThemeMode {
    let prefers_dark = if appearance.high_contrast {
        appearance.contrast_theme_is_dark
    } else {
        match preference {
            StoredAppearance::System => !matches!(system_theme, Some(egui::Theme::Light)),
            StoredAppearance::Light => false,
            StoredAppearance::Dark => true,
        }
    };
    ThemeMode::from_system(prefers_dark, appearance.high_contrast)
}

impl eframe::App for ProductShellApp {
    fn save(&mut self, _storage: &mut dyn eframe::Storage) {
        self.persist_window_placements();
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.vosk_models.poll();
        self.feedback.poll();
        // Complete explicit model activation even when the root window is hidden.
        self.apply_validated_model();
        self.updates
            .poll(self.maintenance_idle() && !self.setup_mutation_active());
        self.apply_companion_hide(ctx);
        if matches!(self.route, UiRoute::Meetings | UiRoute::Actions) {
            self.ensure_meeting_workspace();
        }
        if let Some(snapshot) = self
            .meeting_workspace
            .as_ref()
            .and_then(|worker| worker.snapshot_after(self.meeting_snapshot.revision))
        {
            let deletion_changed =
                snapshot.deletion_revision != self.meeting_snapshot.deletion_revision;
            self.meeting_snapshot = snapshot;
            if deletion_changed {
                if self.meeting_snapshot.deletion_failed {
                    self.set_error(self.meeting_snapshot.deletion_notice.clone());
                } else {
                    self.clear_library_search();
                    self.history_loader.invalidate();
                    self.shell.clear_history_detail();
                    self.notice = Some(InlineNotice {
                        kind: NoticeKind::Information,
                        title: "Selected data deleted".into(),
                        detail: self.meeting_snapshot.deletion_notice.clone(),
                        action: None,
                    });
                }
                self.refresh();
            }
            let mut workspace = self.meeting_snapshot.clone();
            workspace.available_models = self
                .readiness
                .ollama
                .models
                .iter()
                .map(|model| model.name.clone())
                .collect();
            self.shell.apply_workspace_snapshot(workspace);
        }
        self.shell.set_theme(resolve_theme(
            self.bridge.settings().appearance.theme,
            ctx.system_theme(),
            system_appearance(),
        ));
        while let Ok(control) = self.controls.try_recv() {
            match control {
                ProductShellControl::Feedback => {
                    self.restore_main_window(ctx);
                    self.window_visible = true;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    let idle = self.runtime_status == UiRuntimeStatus::Ready
                        && !self.setup_mutation_active()
                        && self.meeting_snapshot.capture
                            == phorminx_ui::workspace::CaptureState::Idle;
                    self.feedback
                        .open(self.bridge.settings(), &self.store, idle);
                }
                ProductShellControl::StartMeeting | ProductShellControl::TriggerAction(_) => {
                    self.ensure_meeting_workspace();
                    self.open_companion(ctx);
                    if let Some(worker) = &self.meeting_workspace {
                        let result = match control {
                            ProductShellControl::TriggerAction(action) => {
                                worker.trigger_saved_action(action)
                            }
                            _ => worker.send(phorminx_ui::workspace::WorkspaceEvent::StartMeeting),
                        };
                        if let Err(message) = result {
                            self.set_error(message);
                        }
                    }
                }
                ProductShellControl::FocusActions => {
                    self.restore_main_window(ctx);
                    if self.route == UiRoute::Setup {
                        self.setup_features.deactivate();
                    }
                    self.history_loader.invalidate();
                    self.shell.clear_history_detail();
                    self.window_visible = true;
                    self.route = UiRoute::Actions;
                    self.ensure_meeting_workspace();
                    self.refresh();
                    self.shell.show_workspace_actions();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                }
                ProductShellControl::Focus(route) => {
                    self.restore_main_window(ctx);
                    if self.route == UiRoute::Setup && route != UiRoute::Setup {
                        self.setup_features.deactivate();
                    } else if should_activate_setup_features(self.route, route, self.window_visible)
                    {
                        self.setup_features.activate(self.bridge.settings());
                    }
                    self.window_visible = true;
                    self.route = route;
                    if self.route != UiRoute::History {
                        self.history_loader.invalidate();
                        self.shell.clear_history_detail();
                    }
                    self.shell.request_route_focus();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(ViewportCommand::Focus);
                    self.refresh();
                    if self.route == UiRoute::History {
                        self.ensure_history_detail();
                    }
                }
                ProductShellControl::SetRuntimeStatus(status) => {
                    self.runtime_status = status;
                    if let Some(worker) = &self.library_search {
                        worker.handle().set_paused(library_runtime_busy(status));
                    }
                    self.shell.set_runtime_status(map_runtime_status(status));
                }
                ProductShellControl::Refresh => {
                    self.refresh();
                    if self.route == UiRoute::History {
                        self.ensure_history_detail();
                    }
                }
                ProductShellControl::ModelDownloadProgress(percent) => {
                    self.download_active = true;
                    self.notice = Some(InlineNotice {
                        kind: NoticeKind::Information,
                        title: "Acquiring the local instrument".to_owned(),
                        detail: format!("Downloading and verifying the pinned model · {percent}%"),
                        action: Some("Cancel download".to_owned()),
                    });
                    self.refresh();
                }
                ProductShellControl::ModelDownloaded { path, variant } => {
                    self.download_active = false;
                    let mut settings = self.bridge.settings().clone();
                    settings.recognition.model_path = path;
                    settings.recognition.accurate_model = variant;
                    settings.startup.onboarding_complete = true;
                    self.execute(UiCommand::SaveSettings(settings));
                }
                ProductShellControl::ModelDownloadFailed => {
                    self.download_active = false;
                    self.set_error("The verified model could not be downloaded. Your previous model was not changed.".to_owned());
                    self.refresh();
                }
                ProductShellControl::VoskInstallFailed(message) => {
                    self.set_error(message);
                    self.refresh();
                }
                ProductShellControl::VoskInstalled => self.refresh(),
                ProductShellControl::ActivationBlocked(message) => {
                    self.set_error(message);
                    self.refresh();
                }
                // The review panel exists only in the Tauri shell.
                ProductShellControl::OpenReview(_) | ProductShellControl::ReviewResult { .. } => {}
                ProductShellControl::MessageContact { .. } | ProductShellControl::OpenMessages => {
                    self.set_error("Messaging is available in the new Phorminx window.".into());
                    self.refresh();
                }
                ProductShellControl::Investigation(_) => {
                    self.set_error(
                        "Investigations are available in the new Phorminx window.".into(),
                    );
                    self.refresh();
                }
                ProductShellControl::IntegrationTrigger {
                    app_id, action_id, ..
                } => {
                    if let Some(service) = crate::integrations::Service::try_global() {
                        let _ = std::thread::Builder::new()
                            .name("phorminx-integration-trigger".into())
                            .spawn(move || {
                                let _ = service.trigger(&app_id, &action_id);
                            });
                    }
                }
                ProductShellControl::Quit => {
                    let _ = phorminx_windows::set_global_shortcut_capture(false);
                    let _ = self.events.send(ProductShellEvent::ShortcutCapture(false));
                    if let Some(worker) = &self.library_search {
                        worker.handle().set_paused(true);
                    }
                    self.setup_features.deactivate();
                    self.history_loader.invalidate();
                    self.quit_pending = true;
                }
            }
        }
        match self.readiness_rx.try_recv() {
            Ok(readiness) => {
                self.readiness_in_flight = false;
                if self.readiness_refresh_pending {
                    self.readiness_refresh_pending = false;
                    self.request_readiness(UiVoskProbe::FullValidation);
                    return;
                }
                self.readiness = readiness;
                self.configure_library();
                self.setup_features.reconfigure(self.bridge.settings());
                if let Some(center) = self.setup_center.as_mut()
                    && center
                        .replan(self.bridge.settings(), &self.readiness)
                        .is_err()
                {
                    self.set_error("A safe setup plan could not be created.".to_owned());
                }
                self.refresh();
            }
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
        }
        if let Some(center) = self.setup_center.as_mut() {
            match center.poll() {
                Ok(true) => {
                    let terminal = center.terminal();
                    self.refresh();
                    if terminal {
                        let previous_recognition = self.bridge.settings().recognition.clone();
                        if self.bridge.reload_settings().is_err() {
                            self.set_error(
                                "Updated setup settings could not be reloaded.".to_owned(),
                            );
                        } else if self.bridge.settings().recognition != previous_recognition {
                            let _ = self.events.send(ProductShellEvent::RuntimeReloadRequested(
                                UiMutation::SettingsSaved,
                            ));
                        }
                        self.readiness =
                            UiReadinessSnapshot::checking(self.bridge.settings(), &self.store);
                        self.request_readiness(UiVoskProbe::FullValidation);
                        self.setup_features.refresh_local_features();
                    }
                }
                Ok(false) => {}
                Err(message) => {
                    self.set_error(message.to_owned());
                    self.setup_center = None;
                    self.refresh();
                }
            }
        }
        let feature_poll = self.setup_features.poll();
        if feature_poll.settings_refresh && self.bridge.reload_settings().is_err() {
            self.set_error(
                "Updated setup settings could not be reloaded in the control panel.".to_owned(),
            );
        }
        if feature_poll.runtime_reload {
            if self.bridge.reload_settings().is_err() {
                self.set_error("Updated setup settings could not be reloaded.".to_owned());
            } else {
                let _ = self.events.send(ProductShellEvent::RuntimeReloadRequested(
                    UiMutation::SettingsSaved,
                ));
                self.setup_features.reconfigure(self.bridge.settings());
            }
        }
        if feature_poll.changed {
            self.refresh();
        }
        if self.quit_pending && !self.quitting {
            let ready = self
                .meeting_workspace
                .as_ref()
                .is_none_or(|worker| worker.is_finished() || self.meeting_snapshot.shutdown_ready);
            if ready {
                self.quitting = true;
                self.window_visible = false;
                if self.root_companion {
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
                self.restore_main_window(ctx);
                ctx.send_viewport_cmd(ViewportCommand::Close);
            } else {
                if let Some(worker) = &self.meeting_workspace {
                    let _ = worker.request_shutdown();
                }
                if !self.window_visible || self.route != UiRoute::Meetings {
                    self.window_visible = true;
                    self.route = UiRoute::Meetings;
                    self.refresh();
                    ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                }
                let mut workspace = self.meeting_snapshot.clone();
                workspace.notice = if workspace.shutdown_error.is_empty() {
                    "Finishing recording and saving session text before quitting…".into()
                } else {
                    workspace.shutdown_error.clone()
                };
                self.shell.apply_workspace_snapshot(workspace);
            }
        }
        if ctx.input(|input| input.viewport().close_requested())
            && self.quit_pending
            && !self.quitting
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
        } else if ctx.input(|input| input.viewport().close_requested()) && !self.quitting {
            self.close_root_companion(ctx);
            let _ = phorminx_windows::set_global_shortcut_capture(false);
            let _ = self.events.send(ProductShellEvent::ShortcutCapture(false));
            self.clear_library_search();
            self.setup_features.deactivate();
            self.window_visible = false;
            self.history_loader.invalidate();
            self.shell.clear_history_detail();
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(ViewportCommand::Visible(false));
            let _ = self.events.send(ProductShellEvent::Hidden);
        }
        // The fixed repaint cadence below observes background completion. We
        // intentionally process controls and close requests first so a stale
        // copy cannot win a navigation or shutdown race.
        if !self.quitting
            && self
                .library_search
                .as_ref()
                .is_some_and(|worker| worker.take_invalidated())
        {
            self.invalidate_library_sources();
        }
        if !self.quitting
            && self.route == UiRoute::History
            && let Some(result) = self.history_loader.take_result()
        {
            self.apply_history_result(result, ctx);
        }
        if !self.quitting {
            // The worker has a bounded latest-result mailbox; polling never waits
            // for SQLite, an embedding model, or a network response.
            if let Some(update) = self
                .library_search
                .as_ref()
                .and_then(|worker| worker.try_recv())
            {
                self.apply_library_update(update);
            }
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let idle = self.runtime_status == UiRuntimeStatus::Ready
            && !self.feedback.is_busy()
            && self.meeting_snapshot.capture == phorminx_ui::workspace::CaptureState::Idle;
        let operations_idle = self.maintenance_idle() && !self.setup_mutation_active();
        let feedback_ready = idle && !self.setup_mutation_active();
        self.feedback.show(
            ui.ctx(),
            self.bridge.settings(),
            &self.store,
            feedback_ready,
        );
        self.updates.show(ui.ctx(), operations_idle);
        self.vosk_models.show(ui.ctx(), operations_idle);
        if self.root_companion {
            let viewport = ui.input(|input| input.viewport().clone());
            if viewport.title.as_deref() == Some(COMPANION_TITLE)
                && !self.check_native_window_placement(ui.ctx(), &viewport, true, true)
            {
                self.remember_companion_geometry(&viewport);
            }
            self.shell.show_meeting_companion(ui);
        } else {
            if self.window_visible {
                let viewport = ui.input(|input| input.viewport().clone());
                if viewport.title.as_deref() == Some("Phorminx")
                    && !self.check_native_window_placement(ui.ctx(), &viewport, false, true)
                {
                    self.remember_main_geometry(&viewport);
                }
            }
            self.shell.show(ui);
        }
        if self.companion_open && !self.root_companion && !self.quitting {
            let ctx = ui.ctx().clone();
            if self.child_position_check_pending {
                self.repair_saved_companion_geometry(
                    ui.input(|input| input.viewport().native_pixels_per_point)
                        .unwrap_or_else(system_pixels_per_point),
                );
            }
            ctx.show_viewport_immediate(
                egui::ViewportId::from_hash_of("phorminx-meeting-companion"),
                companion_viewport(self.companion_window_geometry),
                |ui, _| {
                    let viewport = ui.input(|input| input.viewport().clone());
                    if !self.check_native_window_placement(ui.ctx(), &viewport, true, false) {
                        self.remember_companion_geometry(&viewport);
                    }
                    if ui.input(|i| i.viewport().close_requested()) {
                        self.companion_open = false;
                        self.persist_window_placements();
                    }
                    self.shell.show_meeting_companion(ui);
                    ui.ctx().request_repaint_after(Duration::from_millis(100));
                },
            );
        }
        for event in self.shell.take_events() {
            if matches!(event, ShellEvent::Navigate(_)) && self.companion_open {
                self.restore_main_window(ui.ctx());
                self.window_visible = true;
                ui.ctx()
                    .send_viewport_cmd_to(egui::ViewportId::ROOT, ViewportCommand::Visible(true));
                ui.ctx().send_viewport_cmd_to(
                    egui::ViewportId::ROOT,
                    ViewportCommand::Minimized(false),
                );
                ui.ctx()
                    .send_viewport_cmd_to(egui::ViewportId::ROOT, ViewportCommand::Focus);
            }
            self.handle_shell_event(event);
        }
        self.apply_companion_hide(ui.ctx());
    }
}

fn map_snapshot(
    snapshot: UiSnapshot,
    route: UiRoute,
    notice: Option<InlineNotice>,
) -> ShellSnapshot {
    let settings = &snapshot.settings.values;
    let history = snapshot
        .history
        .into_iter()
        .map(|item| HistoryItem {
            id: item.id,
            time: format_timestamp(item.created_at_ms),
            application: item
                .target_executable
                .unwrap_or_else(|| "Unknown application".to_owned()),
            language: item.language.unwrap_or_else(|| "Automatic".to_owned()),
            output_preview: item.selected_output_preview,
            preview_truncated: item.preview_truncated,
            variants: HistoryVariantAvailability {
                output: item.variants.output,
                raw: item.variants.raw,
                normalized: item.variants.normalized,
                cleaned: item.variants.cleaned,
            },
            loaded: None,
            latency: item.release_to_insert_duration_ms.map_or_else(
                || {
                    format_duration(
                        item.stt_duration_ms,
                        item.formatting_duration_ms,
                        item.insertion_duration_ms,
                    )
                },
                |duration| format!("{duration} ms"),
            ),
            warning: item.warnings.first().cloned(),
        })
        .collect();
    let lexicon = snapshot
        .lexicon
        .into_iter()
        .map(|item| LexiconEntry {
            id: item.id,
            spoken: item.alias,
            written: item.canonical,
            language: item.language.unwrap_or_else(|| "Every language".to_owned()),
            scope: item
                .app_executable
                .unwrap_or_else(|| "Everywhere".to_owned()),
            case_policy: map_case_policy(item.case_policy),
            enabled: item.enabled,
        })
        .collect();
    let profiles = snapshot
        .profiles
        .into_iter()
        .map(|item| ApplicationProfile {
            executable: item.executable,
            formatting: formatting_style_label(item.formatting_style).to_owned(),
            language: item
                .language
                .unwrap_or_else(|| "Default language".to_owned()),
            insertion: insertion_label(item.insertion_preference).to_owned(),
            blocked: item.deny,
            custom_instruction: item.custom_instructions.unwrap_or_default(),
        })
        .collect();
    let microphone = &snapshot.readiness.microphone;
    let whisper = &snapshot.readiness.whisper;
    let vosk = &snapshot.readiness.vosk;
    let ollama = &snapshot.readiness.ollama;
    let whisper_name = snapshot
        .settings
        .resolved_model_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Not selected")
        .to_owned();
    ShellSnapshot {
        workspace: Default::default(),
        route: map_route(route),
        status: map_runtime_status(snapshot.runtime_status),
        shortcut: settings.interaction.launcher_shortcut.clone(),
        systems: vec![
            SystemReadiness::new(
                "Microphone",
                microphone.message.clone(),
                map_readiness(microphone.state),
            ),
            SystemReadiness::new(
                "Whisper",
                whisper.message.clone(),
                map_readiness(whisper.state),
            ),
            SystemReadiness::new("Vosk", vosk.message.clone(), map_readiness(vosk.state)),
            SystemReadiness::new(
                "Ollama",
                ollama.message.clone(),
                map_readiness(ollama.state),
            ),
        ],
        history_enabled: snapshot.history_enabled,
        interrupted: snapshot
            .interrupted
            .into_iter()
            .map(|record| (record.session, format_timestamp(record.updated_at_ms)))
            .collect(),
        history,
        library: LibrarySnapshot::default(),
        lexicon,
        profiles,
        whisper: ModelSystem {
            name: "Whisper".to_owned(),
            selected: Some(whisper_name),
            detail: whisper.message.clone(),
            state: map_readiness(whisper.state),
            installed: Vec::new(),
        },
        vosk: ModelSystem {
            name: "Vosk Instant".to_owned(),
            selected: vosk
                .model_path
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned),
            detail: vosk.message.clone(),
            state: map_readiness(vosk.state),
            installed: Vec::new(),
        },
        ollama: ModelSystem {
            name: "Ollama".to_owned(),
            selected: ollama.selected.clone(),
            detail: ollama.message.clone(),
            state: map_readiness(ollama.state),
            installed: ollama
                .models
                .iter()
                .map(|model| model.name.clone())
                .collect(),
        },
        settings: map_settings(settings, microphone),
        setup: setup_snapshot(microphone, whisper, vosk, ollama),
        notice,
    }
}

fn should_activate_setup_features(
    current: UiRoute,
    destination: UiRoute,
    window_visible: bool,
) -> bool {
    destination == UiRoute::Setup && (current != UiRoute::Setup || !window_visible)
}

fn map_snapshot_with_setup(
    snapshot: UiSnapshot,
    route: UiRoute,
    notice: Option<InlineNotice>,
    setup: Option<SetupSnapshot>,
) -> ShellSnapshot {
    let mut mapped = map_snapshot(snapshot, route, notice);
    if let Some(setup) = setup {
        mapped.setup = setup;
    } else {
        mapped.setup = unavailable_setup_snapshot();
    }
    mapped
}

fn unavailable_setup_snapshot() -> SetupSnapshot {
    SetupSnapshot {
        stage: SetupStage::Blocked,
        summary: "Transactional asset repair is unavailable in this session. Local refinement and measurement remain independently inspectable.".to_owned(),
        ..SetupSnapshot::default()
    }
}

fn setup_snapshot(
    microphone: &crate::ui_bridge::UiMicrophoneReadiness,
    whisper: &crate::ui_bridge::UiWhisperReadiness,
    vosk: &crate::ui_bridge::UiVoskReadiness,
    ollama: &crate::ui_bridge::UiOllamaReadiness,
) -> SetupSnapshot {
    let core_ready = microphone.state == UiReadinessState::Ready
        && (whisper.state == UiReadinessState::Ready || vosk.state == UiReadinessState::Ready);
    SetupSnapshot {
        stage: if [microphone.state, whisper.state, vosk.state, ollama.state]
            .contains(&UiReadinessState::Checking)
        {
            SetupStage::Discovering
        } else if core_ready {
            SetupStage::Ready
        } else {
            SetupStage::Blocked
        },
        summary: if core_ready {
            "Core local dictation is operational. Optional systems are reported separately."
                .to_owned()
        } else {
            "One or more required local capabilities need attention.".to_owned()
        },
        capabilities: vec![
            SetupCapability {
                id: "microphone".to_owned(),
                name: "Microphone".to_owned(),
                detail: microphone.message.clone(),
                state: map_readiness(microphone.state),
                remedy: (microphone.state == UiReadinessState::NeedsAttention).then(|| {
                    "Choose an available microphone or inspect Windows privacy access.".to_owned()
                }),
            },
            SetupCapability {
                id: "accurate-recognition".to_owned(),
                name: "Accurate recognition".to_owned(),
                detail: whisper.message.clone(),
                state: map_readiness(whisper.state),
                remedy: (whisper.state == UiReadinessState::NeedsAttention)
                    .then(|| "Verify or acquire a compatible Whisper model.".to_owned()),
            },
            SetupCapability {
                id: "instant-recognition".to_owned(),
                name: "Instant recognition".to_owned(),
                detail: vosk.message.clone(),
                state: map_readiness(vosk.state),
                remedy: (vosk.state == UiReadinessState::NeedsAttention).then(|| {
                    "Verify or acquire matching Vosk runtime and model assets.".to_owned()
                }),
            },
            SetupCapability {
                id: "ollama".to_owned(),
                name: "Local refinement".to_owned(),
                detail: ollama.message.clone(),
                state: if ollama.state == UiReadinessState::NeedsAttention {
                    Readiness::Optional
                } else {
                    map_readiness(ollama.state)
                },
                remedy: (ollama.state == UiReadinessState::NeedsAttention)
                    .then(|| "Optional. Light formatting remains ready without Ollama.".to_owned()),
            },
        ],
        actions: Vec::new(),
        recommendation: None,
        ..SetupSnapshot::default()
    }
}

fn map_settings(
    settings: &Settings,
    readiness: &crate::ui_bridge::UiMicrophoneReadiness,
) -> SettingsSnapshot {
    let mut microphones = vec!["Windows default".to_owned()];
    microphones.extend(readiness.devices.iter().map(|device| device.name.clone()));
    SettingsSnapshot {
        appearance: match settings.appearance.theme {
            StoredAppearance::System => ShellAppearance::System,
            StoredAppearance::Light => ShellAppearance::Light,
            StoredAppearance::Dark => ShellAppearance::Dark,
        },
        microphone: settings
            .recognition
            .microphone
            .clone()
            .unwrap_or_else(|| "Windows default".to_owned()),
        microphones,
        recording_mode: match settings.interaction.recording_mode {
            RecordingMode::Hold => ShellRecording::Hold,
            RecordingMode::Toggle => ShellRecording::Toggle,
        },
        launcher_shortcut: settings.interaction.launcher_shortcut.clone(),
        direct_dictation_shortcut: settings
            .interaction
            .direct_dictation_shortcut
            .clone()
            .unwrap_or_default(),
        language: match settings.recognition.language.as_str() {
            "en" => "English".to_owned(),
            "pt-br" => "Português (Brasil)".to_owned(),
            other => other.to_owned(),
        },
        recognition_mode: match settings.recognition.mode {
            RecognitionMode::Instant => ShellRecognitionMode::Instant,
            RecognitionMode::Accurate => ShellRecognitionMode::Accurate,
        },
        formatting: map_formatting(settings.formatting.strength),
        custom_instruction: settings
            .formatting
            .custom_instructions
            .clone()
            .unwrap_or_default(),
        minimum_rms: settings.recognition.minimum_rms.to_string(),
        ollama_lifecycle: match settings.formatting.ollama_lifecycle {
            OllamaLifecycle::Instant => ShellLifecycle::Instant,
            OllamaLifecycle::Balanced => ShellLifecycle::Balanced,
            OllamaLifecycle::MemorySaver => ShellLifecycle::MemorySaver,
        },
        model_path: settings.recognition.model_path.display().to_string(),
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
        accurate_model: map_accurate_model(settings.recognition.accurate_model),
        accurate_backend: match settings.recognition.accurate_backend {
            AccurateBackendPreference::Auto => ShellAccurateBackend::Auto,
            AccurateBackendPreference::Vulkan => ShellAccurateBackend::Vulkan,
            AccurateBackendPreference::Cpu => ShellAccurateBackend::Cpu,
        },
        history_retention: history_label(settings.privacy.history_retention).to_owned(),
        launch_at_login: settings.startup.launch_at_login,
    }
}

fn apply_settings_snapshot(current: &Settings, form: &SettingsSnapshot) -> Settings {
    let mut settings = current.clone();
    settings.appearance.theme = match form.appearance {
        ShellAppearance::System => StoredAppearance::System,
        ShellAppearance::Light => StoredAppearance::Light,
        ShellAppearance::Dark => StoredAppearance::Dark,
    };
    settings.recognition.microphone =
        (form.microphone != "Windows default").then(|| form.microphone.clone());
    settings.recognition.language = match form.language.as_str() {
        "English" => "en",
        "Português (Brasil)" => "pt-br",
        other => other,
    }
    .to_owned();
    settings.recognition.mode = match form.recognition_mode {
        ShellRecognitionMode::Instant => RecognitionMode::Instant,
        ShellRecognitionMode::Accurate => RecognitionMode::Accurate,
    };
    settings.interaction.recording_mode = match form.recording_mode {
        ShellRecording::Hold => RecordingMode::Hold,
        ShellRecording::Toggle => RecordingMode::Toggle,
    };
    settings.interaction.launcher_shortcut = form.launcher_shortcut.clone();
    settings.interaction.direct_dictation_shortcut =
        optional(form.direct_dictation_shortcut.trim().to_owned());
    settings.formatting.strength = unmap_formatting(form.formatting);
    settings.formatting.custom_instructions =
        (form.formatting == ShellFormatting::Custom).then(|| form.custom_instruction.clone());
    settings.recognition.minimum_rms = form.minimum_rms.trim().parse().unwrap_or(f32::NAN);
    settings.formatting.ollama_lifecycle = match form.ollama_lifecycle {
        ShellLifecycle::Instant => OllamaLifecycle::Instant,
        ShellLifecycle::Balanced => OllamaLifecycle::Balanced,
        ShellLifecycle::MemorySaver => OllamaLifecycle::MemorySaver,
    };
    settings.recognition.model_path = PathBuf::from(form.model_path.trim());
    settings.recognition.instant_model_path = PathBuf::from(form.instant_model_path.trim());
    settings.recognition.instant_runtime_path = PathBuf::from(form.instant_runtime_path.trim());
    settings.recognition.accurate_model = unmap_accurate_model(form.accurate_model);
    settings.recognition.accurate_backend = match form.accurate_backend {
        ShellAccurateBackend::Auto => AccurateBackendPreference::Auto,
        ShellAccurateBackend::Vulkan => AccurateBackendPreference::Vulkan,
        ShellAccurateBackend::Cpu => AccurateBackendPreference::Cpu,
    };
    settings.privacy.history_retention = match form.history_retention.as_str() {
        "Off" => HistoryRetention::Disabled,
        "1 day" => HistoryRetention::OneDay,
        "30 days" => HistoryRetention::ThirtyDays,
        "Indefinitely" => HistoryRetention::Indefinite,
        _ => HistoryRetention::SevenDays,
    };
    settings.startup.launch_at_login = form.launch_at_login;
    settings.startup.onboarding_complete = true;
    settings
}

fn map_accurate_model(value: AccurateModelVariant) -> ShellAccurateModel {
    match value {
        AccurateModelVariant::TinyEnglish => ShellAccurateModel::TinyEnglish,
        AccurateModelVariant::BaseEnglish => ShellAccurateModel::BaseEnglish,
        AccurateModelVariant::TinyMultilingual => ShellAccurateModel::TinyMultilingual,
        AccurateModelVariant::BaseMultilingual => ShellAccurateModel::BaseMultilingual,
        AccurateModelVariant::LargeV3Turbo => ShellAccurateModel::LargeV3Turbo,
        AccurateModelVariant::Custom => ShellAccurateModel::Custom,
    }
}

fn unmap_accurate_model(value: ShellAccurateModel) -> AccurateModelVariant {
    match value {
        ShellAccurateModel::TinyEnglish => AccurateModelVariant::TinyEnglish,
        ShellAccurateModel::BaseEnglish => AccurateModelVariant::BaseEnglish,
        ShellAccurateModel::TinyMultilingual => AccurateModelVariant::TinyMultilingual,
        ShellAccurateModel::BaseMultilingual => AccurateModelVariant::BaseMultilingual,
        ShellAccurateModel::LargeV3Turbo => AccurateModelVariant::LargeV3Turbo,
        ShellAccurateModel::Custom => AccurateModelVariant::Custom,
    }
}

fn optional(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}
fn map_route(route: UiRoute) -> Route {
    match route {
        UiRoute::Home => Route::Home,
        UiRoute::Meetings => Route::Meetings,
        UiRoute::Actions => Route::Actions,
        UiRoute::Setup => Route::Setup,
        UiRoute::History => Route::History,
        UiRoute::Lexicon => Route::Lexicon,
        UiRoute::Profiles => Route::Profiles,
        UiRoute::Models => Route::Models,
        UiRoute::Settings => Route::Settings,
        UiRoute::SettingsShortcuts => Route::SettingsShortcuts,
        UiRoute::SettingsDictation => Route::SettingsDictation,
        UiRoute::SettingsFormatting => Route::SettingsFormatting,
        UiRoute::SettingsAppearance => Route::SettingsAppearance,
        UiRoute::SettingsPrivacy => Route::SettingsPrivacy,
    }
}
fn unmap_route(route: Route) -> UiRoute {
    match route {
        Route::Home => UiRoute::Home,
        Route::Meetings => UiRoute::Meetings,
        Route::Actions => UiRoute::Actions,
        Route::Setup => UiRoute::Setup,
        Route::History => UiRoute::History,
        Route::Lexicon => UiRoute::Lexicon,
        Route::Profiles => UiRoute::Profiles,
        Route::Models => UiRoute::Models,
        Route::Settings => UiRoute::Settings,
        Route::SettingsShortcuts => UiRoute::SettingsShortcuts,
        Route::SettingsDictation => UiRoute::SettingsDictation,
        Route::SettingsFormatting => UiRoute::SettingsFormatting,
        Route::SettingsAppearance => UiRoute::SettingsAppearance,
        Route::SettingsPrivacy => UiRoute::SettingsPrivacy,
    }
}

fn map_runtime_status(status: UiRuntimeStatus) -> RuntimeStatus {
    match status {
        UiRuntimeStatus::Starting => RuntimeStatus::Transcribing,
        UiRuntimeStatus::Ready => RuntimeStatus::Ready,
        UiRuntimeStatus::Listening => RuntimeStatus::Listening,
        UiRuntimeStatus::Transcribing => RuntimeStatus::Transcribing,
        UiRuntimeStatus::Refining => RuntimeStatus::Refining,
        UiRuntimeStatus::Inserted => RuntimeStatus::Inserted,
        UiRuntimeStatus::Copied => RuntimeStatus::Copied,
        UiRuntimeStatus::NoSpeech | UiRuntimeStatus::NeedsAttention => {
            RuntimeStatus::NeedsAttention
        }
    }
}

fn library_runtime_busy(status: UiRuntimeStatus) -> bool {
    matches!(
        status,
        UiRuntimeStatus::Starting
            | UiRuntimeStatus::Listening
            | UiRuntimeStatus::Transcribing
            | UiRuntimeStatus::Refining
    )
}

fn normalize_library_query(query: &str) -> String {
    query.trim().chars().take(1024).collect()
}
fn map_readiness(state: UiReadinessState) -> Readiness {
    match state {
        UiReadinessState::Checking => Readiness::Working,
        UiReadinessState::Ready => Readiness::Ready,
        UiReadinessState::NeedsAttention => Readiness::Error,
    }
}
fn map_formatting(value: FormattingStrength) -> ShellFormatting {
    match value {
        FormattingStrength::Raw => ShellFormatting::Raw,
        FormattingStrength::Light => ShellFormatting::Light,
        FormattingStrength::Balanced => ShellFormatting::Balanced,
        FormattingStrength::Strong => ShellFormatting::Strong,
        FormattingStrength::Structured => ShellFormatting::Structured,
        FormattingStrength::Custom => ShellFormatting::Custom,
    }
}
fn unmap_formatting(value: ShellFormatting) -> FormattingStrength {
    match value {
        ShellFormatting::Raw => FormattingStrength::Raw,
        ShellFormatting::Light => FormattingStrength::Light,
        ShellFormatting::Balanced => FormattingStrength::Balanced,
        ShellFormatting::Strong => FormattingStrength::Strong,
        ShellFormatting::Structured => FormattingStrength::Structured,
        ShellFormatting::Custom => FormattingStrength::Custom,
    }
}
fn map_profile_formatting(value: ShellFormatting) -> FormattingStyle {
    match value {
        ShellFormatting::Raw => FormattingStyle::Raw,
        ShellFormatting::Light => FormattingStyle::Light,
        ShellFormatting::Balanced => FormattingStyle::Balanced,
        ShellFormatting::Strong => FormattingStyle::Strong,
        ShellFormatting::Structured => FormattingStyle::Structured,
        ShellFormatting::Custom => FormattingStyle::Custom,
    }
}
fn map_case_policy(value: CasePolicy) -> LexiconCasePolicy {
    match value {
        CasePolicy::PreserveInput => LexiconCasePolicy::PreserveInput,
        CasePolicy::UseCanonical => LexiconCasePolicy::UseCanonical,
        CasePolicy::Lowercase => LexiconCasePolicy::Lowercase,
        CasePolicy::Uppercase => LexiconCasePolicy::Uppercase,
    }
}
fn unmap_case_policy(value: LexiconCasePolicy) -> CasePolicy {
    match value {
        LexiconCasePolicy::PreserveInput => CasePolicy::PreserveInput,
        LexiconCasePolicy::UseCanonical => CasePolicy::UseCanonical,
        LexiconCasePolicy::Lowercase => CasePolicy::Lowercase,
        LexiconCasePolicy::Uppercase => CasePolicy::Uppercase,
    }
}
fn map_profile_insertion(value: ProfileInsertion) -> InsertionPreference {
    match value {
        ProfileInsertion::Automatic => InsertionPreference::Automatic,
        ProfileInsertion::Direct => InsertionPreference::Direct,
        ProfileInsertion::Clipboard => InsertionPreference::Clipboard,
    }
}
fn formatting_style_label(value: FormattingStyle) -> &'static str {
    match value {
        FormattingStyle::Raw => "Raw",
        FormattingStyle::Light => "Light",
        FormattingStyle::Balanced => "Balanced",
        FormattingStyle::Strong => "Strong",
        FormattingStyle::Structured => "Structured",
        FormattingStyle::Custom => "Custom",
    }
}
fn insertion_label(value: InsertionPreference) -> &'static str {
    match value {
        InsertionPreference::Automatic => "Automatic insertion",
        InsertionPreference::Direct => "Direct insertion",
        InsertionPreference::Clipboard => "Clipboard only",
    }
}
fn history_label(value: HistoryRetention) -> &'static str {
    match value {
        HistoryRetention::Disabled => "Off",
        HistoryRetention::OneDay => "1 day",
        HistoryRetention::SevenDays => "7 days",
        HistoryRetention::ThirtyDays => "30 days",
        HistoryRetention::Indefinite => "Indefinitely",
    }
}
fn format_duration(stt: Option<u64>, formatting: Option<u64>, insertion: Option<u64>) -> String {
    format!(
        "{} ms",
        stt.unwrap_or(0)
            .saturating_add(formatting.unwrap_or(0))
            .saturating_add(insertion.unwrap_or(0))
    )
}
fn format_timestamp(created_at_ms: i64) -> String {
    let seconds = created_at_ms.div_euclid(1_000);
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    format!("{year:04}-{month:02}-{day:02}  {hour:02}:{minute:02} UTC")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let shifted = days_since_epoch + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    (year, month, day)
}
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn companion_input(size: Vec2, minimized: bool) -> egui::RawInput {
        let mut input = egui::RawInput::default();
        let root = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        root.inner_rect = Some(egui::Rect::from_min_size(egui::pos2(80.0, 100.0), size));
        root.outer_rect = Some(egui::Rect::from_min_size(egui::pos2(80.0, 72.0), size));
        root.minimized = Some(minimized);
        root.occluded = Some(false);
        input
    }

    #[test]
    fn hidden_root_companion_bootstraps_using_only_native_commands_and_preserves_main_geometry() {
        let mut fixture = LibraryFixture::new();
        fixture.app.window_visible = false;
        let ctx = egui::Context::default();
        let original = Vec2::new(1400.0, 900.0);
        fixture.app.main_window_resting = MainWindowGeometry {
            position: Some(egui::pos2(80.0, 72.0)),
            size: original,
            maximized: false,
        };
        let output = ctx.run_logic(&companion_input(original, false), |ctx| {
            fixture.app.open_companion(ctx)
        });
        let commands = &output.viewport_commands[&egui::ViewportId::ROOT];
        assert!(commands.contains(&ViewportCommand::Visible(true)));
        assert!(commands.contains(&ViewportCommand::InnerSize(COMPANION_SIZE)));
        assert!(commands.contains(&ViewportCommand::Decorations(true)));
        assert!(commands.contains(&ViewportCommand::Resizable(true)));
        assert!(commands.contains(&ViewportCommand::WindowLevel(egui::WindowLevel::Normal)));
        assert!(
            fixture.app.root_companion && fixture.app.companion_open && fixture.app.window_visible
        );
        assert_eq!(fixture.app.main_window_geometry.unwrap().size, original);
        let _ = ctx.run_logic(&companion_input(COMPANION_SIZE, false), |ctx| {
            fixture.app.open_companion(ctx)
        });
        assert_eq!(fixture.app.main_window_geometry.unwrap().size, original);
        let restored = ctx.run_logic(&companion_input(COMPANION_SIZE, false), |ctx| {
            fixture.app.restore_main_window(ctx)
        });
        let commands = &restored.viewport_commands[&egui::ViewportId::ROOT];
        assert!(commands.contains(&ViewportCommand::InnerSize(original)));
        assert!(commands.contains(&ViewportCommand::OuterPosition(egui::pos2(80.0, 72.0))));
        assert!(commands.contains(&ViewportCommand::WindowLevel(egui::WindowLevel::Normal)));
        assert!(commands.contains(&ViewportCommand::Decorations(true)));
        assert!(!fixture.app.root_companion);
        assert!(
            fixture.app.companion_open,
            "Main focus must migrate the companion, not close it"
        );
        assert!(fixture.app.main_window_geometry.is_none());
    }

    #[test]
    fn minimized_main_bootstraps_companion_and_visible_main_keeps_separate_child() {
        let mut fixture = LibraryFixture::new();
        fixture.app.window_visible = true;
        let ctx = egui::Context::default();
        let output = ctx.run_logic(&companion_input(Vec2::new(1120.0, 760.0), false), |ctx| {
            fixture.app.open_companion(ctx)
        });
        assert!(!fixture.app.root_companion);
        let child = egui::ViewportId::from_hash_of("phorminx-meeting-companion");
        assert!(output.viewport_commands[&child].contains(&ViewportCommand::Focus));
        let output = ctx.run_logic(&companion_input(Vec2::new(1120.0, 760.0), true), |ctx| {
            fixture.app.open_companion(ctx)
        });
        assert!(fixture.app.root_companion);
        assert!(
            output.viewport_commands[&egui::ViewportId::ROOT]
                .contains(&ViewportCommand::Minimized(false))
        );

        // An already existing child is restored even when both the main and
        // child windows are minimized; no duplicate root companion is made.
        let _ = ctx.run_logic(&companion_input(Vec2::new(1120.0, 760.0), true), |ctx| {
            fixture.app.restore_main_window(ctx)
        });
        fixture.app.window_visible = true;
        let mut input = companion_input(Vec2::new(1120.0, 760.0), true);
        input.viewports.insert(
            child,
            egui::ViewportInfo {
                minimized: Some(true),
                ..Default::default()
            },
        );
        let output = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
        assert!(!fixture.app.root_companion);
        assert!(output.viewport_commands[&child].contains(&ViewportCommand::Minimized(false)));
        assert!(
            !output
                .viewport_commands
                .contains_key(&egui::ViewportId::ROOT)
        );

        let mut input = companion_input(Vec2::new(1120.0, 760.0), false);
        input
            .viewports
            .get_mut(&egui::ViewportId::ROOT)
            .unwrap()
            .occluded = Some(true);
        let output = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
        assert!(!fixture.app.root_companion);
        assert!(
            !output
                .viewport_commands
                .contains_key(&egui::ViewportId::ROOT)
        );
    }

    #[test]
    fn companion_close_hides_before_geometry_restore_without_changing_capture_and_can_reopen() {
        let mut fixture = LibraryFixture::new();
        fixture.app.meeting_snapshot.capture = phorminx_ui::workspace::CaptureState::Listening;
        let ctx = egui::Context::default();
        let input = companion_input(Vec2::new(1200.0, 800.0), false);
        fixture.app.main_window_resting = MainWindowGeometry {
            position: Some(egui::pos2(80.0, 72.0)),
            size: Vec2::new(1200.0, 800.0),
            maximized: false,
        };
        let _ = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
        let closed = ctx.run_logic(&input, |ctx| fixture.app.close_root_companion(ctx));
        let commands = &closed.viewport_commands[&egui::ViewportId::ROOT];
        assert_eq!(commands.first(), Some(&ViewportCommand::Visible(false)));
        assert!(
            !fixture.app.window_visible
                && !fixture.app.root_companion
                && !fixture.app.companion_open
        );
        assert_eq!(
            fixture.app.meeting_snapshot.capture,
            phorminx_ui::workspace::CaptureState::Listening
        );
        assert!(commands.contains(&ViewportCommand::InnerSize(Vec2::new(1200.0, 800.0))));
        assert!(commands.contains(&ViewportCommand::Decorations(true)));
        let _ = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
        assert!(fixture.app.root_companion && fixture.app.companion_open);
        assert_eq!(
            fixture.app.main_window_geometry.unwrap().size,
            Vec2::new(1200.0, 800.0)
        );
    }

    #[test]
    fn companion_child_has_native_window_controls_and_restores_last_normal_bounds() {
        let builder = companion_viewport(None);
        assert_eq!(builder.inner_size, Some(COMPANION_SIZE));
        assert_eq!(builder.min_inner_size, Some(COMPANION_MIN_SIZE));
        assert_eq!(builder.decorations, Some(true));
        assert_eq!(builder.resizable, Some(true));
        assert_eq!(builder.close_button, Some(true));
        assert_eq!(builder.minimize_button, Some(true));
        assert_eq!(builder.maximize_button, Some(true));
        assert_eq!(builder.taskbar, Some(true));
        assert_eq!(builder.maximized, Some(false));
        assert_eq!(builder.window_level, Some(egui::WindowLevel::Normal));

        let mut fixture = LibraryFixture::new();
        let mut viewport = egui::ViewportInfo {
            inner_rect: Some(egui::Rect::from_min_size(
                egui::pos2(64.0, 88.0),
                Vec2::new(1100.0, 760.0),
            )),
            outer_rect: Some(egui::Rect::from_min_size(
                egui::pos2(64.0, 52.0),
                Vec2::new(1100.0, 796.0),
            )),
            maximized: Some(false),
            minimized: Some(false),
            ..Default::default()
        };
        fixture.app.remember_companion_geometry(&viewport);
        let builder = companion_viewport(fixture.app.companion_window_geometry);
        assert_eq!(builder.inner_size, Some(Vec2::new(1100.0, 760.0)));
        assert_eq!(builder.position, Some(egui::pos2(64.0, 52.0)));

        // Maximization must retain the restorable size rather than storing the
        // full monitor rectangle as the normal window size.
        viewport.maximized = Some(true);
        viewport.inner_rect = Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            Vec2::new(2560.0, 1440.0),
        ));
        fixture.app.remember_companion_geometry(&viewport);
        let builder = companion_viewport(fixture.app.companion_window_geometry);
        assert_eq!(builder.inner_size, Some(Vec2::new(1100.0, 760.0)));
        assert_eq!(builder.position, Some(egui::pos2(64.0, 52.0)));
        assert_eq!(builder.maximized, Some(true));
    }

    #[test]
    fn companion_placement_survives_restart_without_replacing_main_placement() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("window-geometry.json");
        let placements = WindowPlacements {
            main: MainWindowGeometry {
                position: Some(egui::pos2(80.0, 72.0)),
                size: Vec2::new(1400.0, 900.0),
                maximized: false,
            },
            companion: Some(MainWindowGeometry {
                position: Some(egui::pos2(310.0, 110.0)),
                size: Vec2::new(1080.0, 760.0),
                maximized: true,
            }),
        };
        save_window_placements(&path, placements).unwrap();
        let restored = load_window_placements(&path);
        assert_eq!(restored.main.size, Vec2::new(1400.0, 900.0));
        assert_eq!(restored.main.position, Some(egui::pos2(80.0, 72.0)));
        let companion = companion_viewport(restored.companion);
        assert_eq!(companion.inner_size, Some(Vec2::new(1080.0, 760.0)));
        assert_eq!(companion.position, Some(egui::pos2(310.0, 110.0)));
        assert_eq!(companion.maximized, Some(true));
        save_window_placements(&path, restored).unwrap(); // replaces an existing file on Windows

        let mut fixture = LibraryFixture::new();
        fixture.app.main_window_resting = restored.main;
        fixture.app.companion_window_geometry = restored.companion;
        fixture.app.window_visible = false;
        let ctx = egui::Context::default();
        let input = companion_input(Vec2::new(1400.0, 900.0), false);
        let opened = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
        let commands = &opened.viewport_commands[&egui::ViewportId::ROOT];
        assert!(commands.contains(&ViewportCommand::InnerSize(Vec2::new(1080.0, 760.0))));
        assert!(commands.contains(&ViewportCommand::Maximized(true)));
        assert_eq!(
            fixture.app.main_window_geometry.unwrap().size,
            restored.main.size
        );
        let _ = ctx.run_logic(&input, |ctx| fixture.app.close_root_companion(ctx));
        fixture.app.persist_window_placements();
        let saved_again = load_window_placements(&fixture.app.window_geometry_path);
        assert_eq!(saved_again.main.size, restored.main.size);
        assert_eq!(saved_again.main.position, restored.main.position);
        assert_eq!(
            saved_again.companion.unwrap().size,
            restored.companion.unwrap().size
        );
    }

    #[test]
    fn corrupt_or_unbounded_window_geometry_falls_back_to_safe_defaults() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("window-geometry.json");
        std::fs::write(&path, b"{not-json").unwrap();
        assert_eq!(
            load_window_placements(&path).main.size,
            Vec2::new(1120.0, 760.0)
        );
        std::fs::write(&path, vec![b'x'; 4097]).unwrap();
        assert_eq!(
            load_window_placements(&path).main.size,
            Vec2::new(1120.0, 760.0)
        );
    }

    #[test]
    fn disconnected_monitor_placement_moves_to_real_primary_work_area() {
        let areas = [
            MonitorWorkArea {
                rect: egui::Rect::from_min_max(egui::pos2(-1600.0, 0.0), egui::pos2(0.0, 900.0)),
                primary: false,
            },
            MonitorWorkArea {
                rect: egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1920.0, 1040.0)),
                primary: true,
            },
        ];
        let mut geometry = MainWindowGeometry {
            position: Some(egui::pos2(-1500.0, 90.0)),
            size: Vec2::new(920.0, 720.0),
            maximized: false,
        };
        assert!(relocate_offscreen_geometry(geometry, COMPANION_MIN_SIZE, &areas).is_none());
        geometry.position = Some(egui::pos2(5000.0, 100.0));
        let repaired = relocate_offscreen_geometry(geometry, COMPANION_MIN_SIZE, &areas).unwrap();
        assert_eq!(repaired.position, Some(egui::pos2(500.0, 160.0)));
        assert_eq!(repaired.size, geometry.size);
        assert!(titlebar_reachable(repaired, &areas));
        geometry.position = Some(egui::pos2(1900.0, 80.0));
        geometry.maximized = true;
        let repaired = relocate_offscreen_geometry(geometry, COMPANION_MIN_SIZE, &areas).unwrap();
        assert!(repaired.maximized);
        assert!(titlebar_reachable(repaired, &areas));
    }

    #[cfg(windows)]
    #[test]
    fn windows_monitor_work_areas_are_available_at_current_dpi() {
        let areas = current_monitor_work_areas(system_pixels_per_point());
        assert!(!areas.is_empty());
        assert!(areas.iter().any(|area| area.primary));
        assert!(
            areas
                .iter()
                .all(|area| area.rect.width() > 0.0 && area.rect.height() > 0.0)
        );
    }

    #[cfg(windows)]
    #[test]
    fn disconnected_monitor_saved_position_is_repaired_and_persisted() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("window-geometry.json");
        let areas = current_monitor_work_areas(system_pixels_per_point());
        let beyond = areas
            .iter()
            .map(|area| area.rect.max.x)
            .fold(0.0_f32, f32::max)
            + 5000.0;
        assert!(beyond <= 100_000.0);
        let stale = WindowPlacements {
            main: WindowPlacements::default().main,
            companion: Some(MainWindowGeometry {
                position: Some(egui::pos2(beyond, 200.0)),
                size: COMPANION_SIZE,
                maximized: false,
            }),
        };
        save_window_placements(&path, stale).unwrap();
        let repaired = load_window_placements(&path);
        assert!(titlebar_reachable(repaired.companion.unwrap(), &areas));
        assert_ne!(
            repaired.companion.unwrap().position,
            stale.companion.unwrap().position
        );
        assert_eq!(
            load_window_placements(&path).companion.unwrap().position,
            repaired.companion.unwrap().position
        );
    }

    #[cfg(windows)]
    #[test]
    fn first_native_frame_recovers_unreachable_root_without_touching_capture() {
        let mut fixture = LibraryFixture::new();
        fixture.app.meeting_snapshot.capture = phorminx_ui::workspace::CaptureState::Listening;
        let areas = current_monitor_work_areas(system_pixels_per_point());
        let beyond = areas
            .iter()
            .map(|area| area.rect.max.x)
            .fold(0.0_f32, f32::max)
            + 5000.0;
        let mut input = companion_input(COMPANION_SIZE, false);
        let viewport = input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap();
        viewport.outer_rect = Some(egui::Rect::from_min_size(
            egui::pos2(beyond, 200.0),
            COMPANION_SIZE,
        ));
        viewport.native_pixels_per_point = Some(system_pixels_per_point());
        fixture.app.root_position_check_pending = true;
        let ctx = egui::Context::default();
        let output = ctx.run_logic(&input, |ctx| {
            let viewport = ctx.input(|input| input.viewport().clone());
            assert!(
                fixture
                    .app
                    .check_native_window_placement(ctx, &viewport, true, true)
            );
        });
        let commands = &output.viewport_commands[&egui::ViewportId::ROOT];
        assert!(
            commands
                .iter()
                .any(|cmd| matches!(cmd, ViewportCommand::OuterPosition(_)))
        );
        assert_eq!(
            fixture.app.meeting_snapshot.capture,
            phorminx_ui::workspace::CaptureState::Listening
        );
    }

    #[test]
    fn hide_companion_is_host_only_and_preserves_capture_for_root_and_child() {
        for root_bootstrap in [true, false] {
            let mut fixture = LibraryFixture::new();
            fixture.app.window_visible = !root_bootstrap;
            fixture.app.meeting_snapshot.capture = phorminx_ui::workspace::CaptureState::Listening;
            fixture.app.main_window_resting = MainWindowGeometry {
                position: Some(egui::pos2(80.0, 72.0)),
                size: Vec2::new(1400.0, 900.0),
                maximized: true,
            };
            let ctx = egui::Context::default();
            let mut input = companion_input(Vec2::new(1400.0, 900.0), false);
            input
                .viewports
                .get_mut(&egui::ViewportId::ROOT)
                .unwrap()
                .maximized = Some(true);
            let _ = ctx.run_logic(&input, |ctx| fixture.app.open_companion(ctx));
            fixture.app.handle_shell_event(ShellEvent::Workspace(
                phorminx_ui::workspace::WorkspaceEvent::HideCompanion,
            ));
            assert!(
                fixture.app.meeting_workspace.is_none(),
                "Hiding must not create a worker or send capture commands"
            );
            let hidden = ctx.run_logic(&input, |ctx| fixture.app.apply_companion_hide(ctx));
            assert_eq!(
                fixture.app.meeting_snapshot.capture,
                phorminx_ui::workspace::CaptureState::Listening
            );
            assert!(!fixture.app.companion_open);
            assert!(!fixture.app.root_companion);
            assert_eq!(fixture.app.window_visible, !root_bootstrap);
            if root_bootstrap {
                let commands = &hidden.viewport_commands[&egui::ViewportId::ROOT];
                assert_eq!(commands.first(), Some(&ViewportCommand::Visible(false)));
                assert!(commands.contains(&ViewportCommand::Decorations(true)));
                assert!(commands.contains(&ViewportCommand::InnerSize(Vec2::new(1400.0, 900.0))));
                assert!(commands.contains(&ViewportCommand::Maximized(true)));
            } else {
                let child = egui::ViewportId::from_hash_of("phorminx-meeting-companion");
                assert_eq!(
                    hidden.viewport_commands[&child],
                    vec![ViewportCommand::Visible(false)]
                );
                assert!(
                    !hidden
                        .viewport_commands
                        .contains_key(&egui::ViewportId::ROOT)
                );
            }
            let no_repeat = ctx.run_logic(&input, |ctx| fixture.app.apply_companion_hide(ctx));
            assert!(no_repeat.viewport_commands.is_empty());
        }
    }

    #[test]
    fn qa_maintenance_allows_missing_assets_and_hidden_window_but_excludes_capture() {
        let mut fixture = LibraryFixture::new();
        for visible in [false, true] {
            fixture.app.window_visible = visible;
            for status in [
                UiRuntimeStatus::Ready,
                UiRuntimeStatus::NeedsAttention,
                UiRuntimeStatus::NoSpeech,
                UiRuntimeStatus::Copied,
                UiRuntimeStatus::Inserted,
            ] {
                fixture.app.runtime_status = status;
                assert!(
                    fixture.app.maintenance_idle(),
                    "Repair must remain available in {status:?}, visible={visible}"
                );
            }
            for status in [
                UiRuntimeStatus::Starting,
                UiRuntimeStatus::Listening,
                UiRuntimeStatus::Transcribing,
                UiRuntimeStatus::Refining,
            ] {
                fixture.app.runtime_status = status;
                assert!(
                    !fixture.app.maintenance_idle(),
                    "Maintenance must not interrupt {status:?}"
                );
            }
            fixture.app.runtime_status = UiRuntimeStatus::NeedsAttention;
            for capture in [
                phorminx_ui::workspace::CaptureState::Starting,
                phorminx_ui::workspace::CaptureState::Listening,
                phorminx_ui::workspace::CaptureState::Stopping,
            ] {
                fixture.app.meeting_snapshot.capture = capture;
                assert!(!fixture.app.maintenance_idle());
            }
            fixture.app.meeting_snapshot.capture = phorminx_ui::workspace::CaptureState::Idle;
        }
    }

    #[test]
    fn qa_hidden_maintenance_cannot_activate_without_a_native_validation_proof() {
        let mut fixture = LibraryFixture::new();
        fixture.app.window_visible = false;
        fixture.app.runtime_status = UiRuntimeStatus::NeedsAttention;
        let before = fixture.app.bridge.settings().clone();
        assert!(fixture.app.maintenance_idle());
        fixture.app.apply_validated_model();
        assert_eq!(fixture.app.bridge.settings(), &before);
        assert!(!fixture.app.vosk_models.busy());
    }

    /// Entirely synthetic shell composition: no native window, global shortcut,
    /// clipboard operation, audio device or model discovery is started.
    struct LibraryFixture {
        app: ProductShellApp,
        database: phorminx_persistence::Persistence,
        directory: tempfile::TempDir,
    }

    impl LibraryFixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let store = SettingsStore::new(directory.path().join("settings.toml")).unwrap();
            let mut settings = Settings::default();
            settings.privacy.history_retention = HistoryRetention::Indefinite;
            settings.formatting.strength = FormattingStrength::Light;
            settings.recognition.accurate_model = AccurateModelVariant::Custom;
            settings.recognition.model_path = directory.path().join("synthetic-model.bin");
            std::fs::write(
                &settings.recognition.model_path,
                b"synthetic-not-a-native-model",
            )
            .unwrap();
            store.save(&settings).unwrap();
            let database_path = directory.path().join("synthetic.sqlite3");
            let bridge = UiBridge::open(store.clone(), &database_path).unwrap();
            let readiness = UiReadinessSnapshot::checking(&settings, &store);
            let snapshot = bridge
                .snapshot(
                    UiRuntimeStatus::Ready,
                    readiness.clone(),
                    DEFAULT_HISTORY_LIMIT,
                )
                .unwrap();
            let (_, controls) = mpsc::channel();
            let (events, _) = mpsc::channel();
            let (_, readiness_rx) = mpsc::channel();
            let features = SetupFeatures::open(store.clone(), &settings, false);
            let app = ProductShellApp::new(
                bridge,
                readiness,
                snapshot,
                UiRoute::History,
                UiRuntimeStatus::Ready,
                controls,
                events,
                readiness_rx,
                store,
                None,
                HistoryLoader::new(database_path.clone()),
                None,
                None,
                features,
                true,
                false,
            );
            let database = phorminx_persistence::Persistence::open(database_path).unwrap();
            Self {
                app,
                database,
                directory,
            }
        }

        fn insert(&self, text: &str, time: i64) -> i64 {
            self.database
                .history()
                .insert(&phorminx_persistence::DictationDraft {
                    created_at_ms: time,
                    raw_text: text.into(),
                    normalized_text: None,
                    cleaned_text: None,
                    selected_output: text.into(),
                    language: Some("en".into()),
                    target_executable: None,
                    timings: phorminx_persistence::TimingMetadata::default(),
                    warnings: vec![],
                })
                .unwrap()
                .unwrap()
        }

        fn update(
            &self,
            generation: u64,
            query: &str,
            id: i64,
            excerpt: &str,
        ) -> LibrarySearchUpdate {
            LibrarySearchUpdate {
                generation,
                query: query.into(),
                hits: vec![phorminx_persistence::LibrarySearchHit {
                    history_id: id,
                    created_at_ms: now_ms(),
                    start_char: 0,
                    end_char: excerpt.chars().count(),
                    passage: excerpt.into(),
                    score: 1.0,
                    semantic: false,
                }],
                stats: phorminx_persistence::LibraryIndexStats::default(),
                status: "Synthetic search complete".into(),
                failed: false,
                semantic_available: false,
            }
        }
    }

    #[test]
    fn library_stale_query_cannot_replace_current_hits_or_index_stats() {
        let mut fixture = LibraryFixture::new();
        let id = fixture.insert("current phrase", now_ms());
        fixture
            .app
            .search_library("current".into(), LibrarySearchMode::Keyword);
        let generation = fixture.app.library_generation;
        fixture.app.apply_library_update(fixture.update(
            generation,
            "current",
            id,
            "current phrase",
        ));
        let expected = fixture.app.library.clone();
        let mut stale = fixture.update(
            generation.wrapping_sub(1).max(999),
            "old",
            id,
            "stale phrase",
        );
        stale.stats.indexed_passages = 999;
        fixture.app.apply_library_update(stale);
        assert_eq!(fixture.app.library, expected);
        fixture.app.apply_library_update(fixture.update(
            generation,
            "different query",
            id,
            "wrong phrase",
        ));
        assert_eq!(fixture.app.library, expected);
    }

    #[test]
    fn rejected_shortcut_save_immediately_publishes_error_without_changing_binding() {
        let mut fixture = LibraryFixture::new();
        let original = fixture.app.bridge.settings().interaction.clone();
        let mut candidate = fixture.app.bridge.settings().clone();
        // Missing terminal key is rejected in pure validation, before any
        // RegisterHotKey availability probe or native interaction can occur.
        candidate.interaction.launcher_shortcut = "Ctrl".into();
        assert!(!fixture.app.execute(UiCommand::SaveSettings(candidate)));
        assert_eq!(fixture.app.bridge.settings().interaction, original);
        assert_eq!(fixture.app.store.load().unwrap().interaction, original);
        assert_eq!(
            fixture.app.shell.snapshot().settings.launcher_shortcut,
            original.launcher_shortcut
        );
        let notice = fixture.app.shell.snapshot().notice.as_ref().expect(
            "validation feedback must appear in the current shell snapshot without another event",
        );
        assert_eq!(notice.kind, NoticeKind::Error);
        assert!(
            notice
                .detail
                .contains("Choose a Ctrl combination or a function key.")
        );
        assert!(!notice.detail.contains("Settings could not be saved."));
    }

    #[test]
    fn library_background_progress_never_replaces_explicit_query_results() {
        let mut fixture = LibraryFixture::new();
        let id = fixture.insert("saved phrase", now_ms());
        fixture
            .app
            .search_library("saved".into(), LibrarySearchMode::Keyword);
        fixture.app.apply_library_update(fixture.update(
            fixture.app.library_generation,
            "saved",
            id,
            "saved phrase",
        ));
        let expected = fixture.app.library.results.clone();
        let mut progress = fixture.update(0, "", id, "must never become a result");
        progress.stats.indexed_passages = 12;
        progress.stats.pending_documents = 4;
        progress.stats.total_passages = 10;
        fixture.app.apply_library_update(progress);
        assert_eq!(fixture.app.library.results, expected);
        assert_eq!(fixture.app.library.query, "saved");
        assert_eq!(fixture.app.library.status, LibrarySearchStatus::Ready);
        assert_eq!(fixture.app.library.index.indexed_passages, 12);
        assert_eq!(
            fixture.app.library.index.total_passages, None,
            "adaptive totals are not exact while building"
        );
    }

    #[test]
    fn library_long_unicode_query_round_trips_without_permanent_searching() {
        let mut fixture = LibraryFixture::new();
        let query = format!("  {}  ", "🦀".repeat(1200));
        fixture
            .app
            .search_library(query, LibrarySearchMode::Keyword);
        assert_eq!(fixture.app.library.query.chars().count(), 1024);
        assert_eq!(fixture.app.library.query.len(), 4096);
        let normalized = fixture.app.library.query.clone();
        let mut update = fixture.update(fixture.app.library_generation, &normalized, 1, "");
        update.hits.clear();
        fixture.app.apply_library_update(update);
        assert_eq!(fixture.app.library.status, LibrarySearchStatus::Ready);
    }

    #[test]
    fn library_clear_invalidates_old_results_and_original_selection() {
        let mut fixture = LibraryFixture::new();
        let id = fixture.insert("saved phrase", now_ms());
        fixture
            .app
            .search_library("saved".into(), LibrarySearchMode::Keyword);
        let stale = fixture.update(fixture.app.library_generation, "saved", id, "saved phrase");
        fixture.app.apply_library_update(stale.clone());
        fixture.app.library_selected_history = Some(id);
        fixture.app.handle_shell_event(ShellEvent::ClearHistory);
        assert!(fixture.app.library.results.is_empty());
        assert!(fixture.app.library.query.is_empty());
        assert!(fixture.app.library_selected_history.is_none());
        assert!(fixture.app.shell.snapshot().history.is_empty());
        fixture.app.apply_library_update(stale);
        assert!(fixture.app.library.results.is_empty());
    }

    #[test]
    fn library_old_model_progress_cannot_replace_current_index_readiness() {
        let mut fixture = LibraryFixture::new();
        let mut settings = fixture.app.bridge.settings().clone();
        settings.search.embedding_model = Some("current-embed".into());
        fixture.app.store.save(&settings).unwrap();
        fixture.app.bridge.reload_settings().unwrap();
        fixture.app.readiness.ollama.models = vec![crate::ui_bridge::UiOllamaModel {
            name: "current-embed".into(),
            digest: Some("current-digest".into()),
            size_bytes: Some(123),
            family: None,
        }];
        fixture.app.configure_library();
        let before = fixture.app.library.clone();
        let mut stale = fixture.update(0, "", 1, "unused");
        stale.stats.model_identity = Some(embedding_identity("old-embed", "old-digest"));
        stale.stats.indexed_passages = 999;
        stale.semantic_available = true;
        fixture.app.apply_library_update(stale);
        assert_eq!(fixture.app.library, before);
        let mut current = fixture.update(0, "", 1, "unused");
        current.stats.model_identity = Some(embedding_identity("current-embed", "current-digest"));
        current.stats.indexed_passages = 3;
        current.semantic_available = true;
        fixture.app.apply_library_update(current);
        assert_eq!(fixture.app.library.index.indexed_passages, 3);
    }

    #[test]
    fn library_source_invalidation_drops_exact_text_and_rejects_late_hits() {
        let mut fixture = LibraryFixture::new();
        let id = fixture.insert("source before external change", now_ms());
        fixture.app.refresh();
        fixture.app.shell.select_history(id);
        assert!(fixture.app.shell.set_history_detail(
            id,
            HistoryVariant::Output,
            "source before external change".into()
        ));
        fixture
            .app
            .search_library("source".into(), LibrarySearchMode::Semantic);
        let stale = fixture.update(
            fixture.app.library_generation,
            "source",
            id,
            "source before external change",
        );
        fixture.app.apply_library_update(stale.clone());
        fixture
            .app
            .request_history_detail(id, HistoryVariant::Output);
        fixture.database.history().clear().unwrap();
        fixture.app.invalidate_library_sources();
        assert_eq!(fixture.app.library.query, "source");
        assert_eq!(fixture.app.library.mode, LibrarySearchMode::Semantic);
        assert!(fixture.app.library.results.is_empty());
        assert!(!fixture.app.history_loader.has_current());
        assert!(
            !fixture
                .app
                .shell
                .history_detail_loaded(id, HistoryVariant::Output)
        );
        assert!(fixture.app.shell.snapshot().history.is_empty());
        fixture.app.apply_library_update(stale);
        assert!(fixture.app.library.results.is_empty());
    }

    #[test]
    fn library_shorter_retention_removes_finished_search_excerpts() {
        let mut fixture = LibraryFixture::new();
        let old = now_ms() - 3 * 86_400_000;
        let id = fixture.insert("expired synthetic phrase", old);
        fixture
            .app
            .search_library("expired".into(), LibrarySearchMode::Keyword);
        let stale = fixture.update(
            fixture.app.library_generation,
            "expired",
            id,
            "expired synthetic phrase",
        );
        fixture.app.apply_library_update(stale.clone());
        let mut settings = fixture.app.bridge.settings().clone();
        settings.privacy.history_retention = HistoryRetention::OneDay;
        assert!(fixture.app.execute(UiCommand::SaveSettings(settings)));
        assert!(fixture.app.bridge.history_summary(id).unwrap().is_none());
        assert!(fixture.app.library.results.is_empty());
        fixture.app.apply_library_update(stale);
        assert!(fixture.app.library.results.is_empty());
    }

    #[test]
    fn library_selected_old_hit_loads_exact_original_outside_recent_hundred() {
        let mut fixture = LibraryFixture::new();
        fixture.app.window_visible = true;
        let text = format!("{} matching old passage", "🦀".repeat(9000));
        let old = fixture.insert(&text, now_ms() - 1000);
        for index in 0..105 {
            fixture.insert(&format!("recent synthetic {index}"), now_ms() + index);
        }
        fixture.app.refresh();
        assert_eq!(
            fixture.app.shell.snapshot().history.len(),
            DEFAULT_HISTORY_LIMIT
        );
        assert!(
            !fixture
                .app
                .shell
                .snapshot()
                .history
                .iter()
                .any(|item| item.id == old)
        );
        let previous = fixture.app.shell.snapshot().history[0].id;
        fixture.app.shell.select_history(previous);
        fixture
            .app
            .request_history_detail(previous, HistoryVariant::Output);
        assert!(fixture.app.history_loader.has_current());
        fixture
            .app
            .search_library("matching".into(), LibrarySearchMode::Keyword);
        let mut update = fixture.update(
            fixture.app.library_generation,
            "matching",
            old,
            "matching old passage",
        );
        update.hits[0].start_char = 9001;
        update.hits[0].end_char = text.chars().count();
        fixture.app.apply_library_update(update);
        let passage_id = fixture.app.library.results[0].passage_id.clone();
        fixture
            .app
            .handle_shell_event(ShellEvent::SelectLibraryPassage {
                history_id: old,
                passage_id,
            });
        assert_eq!(
            fixture.app.shell.history_selection(),
            Some((old, HistoryVariant::Output))
        );
        assert!(
            fixture
                .app
                .shell
                .snapshot()
                .history
                .iter()
                .any(|item| item.id == old)
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let result = loop {
            if let Some(result) = fixture.app.history_loader.take_result() {
                break result;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "synthetic reader did not finish"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(result.key.id, old);
        assert_eq!(result.key.intent, HistoryLoadIntent::Detail);
        fixture
            .app
            .apply_history_result(result, &egui::Context::default());
        assert_eq!(
            fixture
                .app
                .shell
                .snapshot()
                .history
                .iter()
                .find(|item| item.id == old)
                .unwrap()
                .text_for(HistoryVariant::Output),
            Some(text.as_str())
        );
    }

    #[test]
    fn library_changed_model_configuration_resubmits_current_query_generation() {
        let mut fixture = LibraryFixture::new();
        fixture.app.runtime_status = UiRuntimeStatus::Listening;
        fixture.app.library_search = Some(
            LibrarySearchWorker::spawn(fixture.directory.path().join("synthetic.sqlite3")).unwrap(),
        );
        fixture.app.configure_library();
        fixture
            .app
            .search_library("a local idea".into(), LibrarySearchMode::Semantic);
        let old_generation = fixture.app.library_generation;
        let mut settings = fixture.app.bridge.settings().clone();
        settings.search.embedding_model = Some("synthetic-embedding-model".into());
        fixture.app.store.save(&settings).unwrap();
        fixture.app.bridge.reload_settings().unwrap();
        fixture.app.configure_library();
        assert!(fixture.app.library_generation > old_generation);
        assert_eq!(fixture.app.library.query, "a local idea");
        assert_eq!(fixture.app.library.status, LibrarySearchStatus::Searching);
        let current = fixture.app.library_generation;
        fixture.app.configure_library();
        assert_eq!(
            fixture.app.library_generation, current,
            "same effective configuration must be idempotent"
        );
    }

    #[test]
    fn automatic_refresh_policy_never_full_loads_vosk() {
        assert_eq!(AUTOMATIC_REFRESH_VOSK_PROBE, UiVoskProbe::LayoutOnly);
        assert_ne!(AUTOMATIC_REFRESH_VOSK_PROBE, UiVoskProbe::FullValidation);
    }

    #[test]
    fn route_mapping_is_bidirectional() {
        for route in [
            UiRoute::Home,
            UiRoute::Setup,
            UiRoute::History,
            UiRoute::Lexicon,
            UiRoute::Profiles,
            UiRoute::Models,
            UiRoute::Settings,
        ] {
            assert_eq!(unmap_route(map_route(route)), route);
        }
    }

    #[test]
    fn reopening_a_hidden_setup_route_reactivates_its_feature_controllers() {
        assert!(should_activate_setup_features(
            UiRoute::Setup,
            UiRoute::Setup,
            false
        ));
        assert!(should_activate_setup_features(
            UiRoute::Home,
            UiRoute::Setup,
            true
        ));
        assert!(!should_activate_setup_features(
            UiRoute::Setup,
            UiRoute::Setup,
            true
        ));
        assert!(!should_activate_setup_features(
            UiRoute::Setup,
            UiRoute::Home,
            false
        ));
    }

    #[test]
    fn history_results_require_the_current_route_selection_and_intent() {
        let detail = HistoryLoadKey {
            id: 7,
            variant: HistoryVariant::Raw,
            intent: HistoryLoadIntent::Detail,
        };
        let copy = HistoryLoadKey {
            intent: HistoryLoadIntent::Copy,
            ..detail
        };
        assert!(history_result_is_current(
            UiRoute::History,
            Some((7, HistoryVariant::Raw)),
            detail
        ));
        assert!(!history_result_is_current(
            UiRoute::Home,
            Some((7, HistoryVariant::Raw)),
            copy
        ));
        assert!(!history_result_is_current(
            UiRoute::History,
            Some((8, HistoryVariant::Raw)),
            copy
        ));
        assert!(!history_result_is_current(
            UiRoute::History,
            Some((7, HistoryVariant::Output)),
            detail
        ));
        assert!(history_result_is_current(
            UiRoute::History,
            Some((7, HistoryVariant::Output)),
            copy
        ));
    }

    #[test]
    fn shell_settings_preserve_unedited_runtime_policy() {
        let mut settings = Settings::default();
        settings.recognition.minimum_rms = 0.123;
        settings.formatting.ollama_model = Some("local:test".to_owned());
        let form = SettingsSnapshot {
            language: "Português (Brasil)".to_owned(),
            minimum_rms: "0.123".to_owned(),
            ..SettingsSnapshot::default()
        };
        let mapped = apply_settings_snapshot(&settings, &form);
        assert_eq!(mapped.recognition.minimum_rms, 0.123);
        assert_eq!(
            mapped.formatting.ollama_model.as_deref(),
            Some("local:test")
        );
        assert_eq!(mapped.recognition.language, "pt-br");
    }

    #[test]
    fn explicit_appearance_overrides_system_but_not_high_contrast() {
        let normal = SystemAppearance {
            high_contrast: false,
            contrast_theme_is_dark: false,
        };
        assert_eq!(
            resolve_theme(StoredAppearance::Dark, Some(egui::Theme::Light), normal),
            ThemeMode::AuthoredDark
        );
        assert_eq!(
            resolve_theme(StoredAppearance::Light, Some(egui::Theme::Dark), normal),
            ThemeMode::AuthoredLight
        );
        let contrast = SystemAppearance {
            high_contrast: true,
            contrast_theme_is_dark: true,
        };
        assert_eq!(
            resolve_theme(StoredAppearance::Light, Some(egui::Theme::Light), contrast),
            ThemeMode::HighContrast
        );
    }

    #[test]
    fn appearance_round_trips_through_the_shell_form() {
        let mut settings = Settings::default();
        settings.appearance.theme = StoredAppearance::Dark;
        let form = map_settings(
            &settings,
            &crate::ui_bridge::UiMicrophoneReadiness {
                state: crate::ui_bridge::UiReadinessState::Ready,
                devices: Vec::new(),
                selected: None,
                message: String::new(),
            },
        );
        assert_eq!(form.appearance, ShellAppearance::Dark);
        assert_eq!(
            apply_settings_snapshot(&settings, &form).appearance.theme,
            StoredAppearance::Dark
        );
    }

    #[test]
    fn history_duration_is_saturating_and_content_free() {
        assert_eq!(format_duration(Some(100), Some(20), None), "120 ms");
    }

    #[test]
    fn history_timestamp_uses_stable_utc_civil_time() {
        assert_eq!(format_timestamp(0), "1970-01-01  00:00 UTC");
        assert_eq!(format_timestamp(1_704_164_645_000), "2024-01-02  03:04 UTC");
    }
}
