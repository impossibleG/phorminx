//! Integrations: local apps that add their own panel to the launcher.
//!
//! An app registers by writing `%LOCALAPPDATA%\Phorminx\integrations\<id>.json`
//! (see docs/ADR-021-INTEGRATIONS.md). Phorminx runs no server: it reads those
//! files, always connects to `127.0.0.1:<port>`, and trusts an answer only
//! when the app signs a fresh challenge with the Ed25519 key from its file.
//! Every request that carries the app's token is preceded by such a check, so
//! a program that grabs the port after the app stops never sees the token.
//!
//! The user approves each app twice: once to pair (the app shows the same code
//! in its own window) and once for its action list. Actions the user has not
//! approved never reach the launcher. Nothing spoken or typed is ever sent:
//! a trigger is an empty POST.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use phorminx_assistant::ProtectedSecret;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ED25519, UnparsedPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Registration files and responses are tiny; anything larger is refused.
const MANIFEST_LIMIT: u64 = 4 * 1024;
const RESPONSE_LIMIT: u64 = 64 * 1024;
/// Launcher refreshes must never wait on a slow app.
pub const STATUS_TIMEOUT: Duration = Duration::from_millis(150);
/// Pairing and triggers run off the UI thread and may take a little longer.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const SIGNING_CONTEXT: &str = "phorminx-integration-status-v1";
const MAX_ACTIONS: usize = 9;
const MAX_TOKEN: usize = 512;
const STORE_FILE: &str = "integrations.json";

// ---------------------------------------------------------------------------
// Registration files

/// What an app wrote into the integrations folder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub id: String,
    pub name: String,
    pub port: u16,
    pub pid: u32,
    pub public_key: [u8; 32],
}

/// Unknown fields are ignored so apps can add their own; only these are used.
#[derive(Deserialize)]
struct ManifestFile {
    v: u32,
    id: String,
    name: String,
    port: u16,
    pid: u32,
    public_key: String,
}

impl Manifest {
    /// Parses one registration file. `stem` is its file name without `.json`,
    /// which must equal the id inside.
    pub fn parse(stem: &str, bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() as u64 > MANIFEST_LIMIT {
            return Err("registration file is too large".into());
        }
        let file: ManifestFile =
            serde_json::from_slice(bytes).map_err(|_| "registration file is not valid")?;
        if file.v != 1 {
            return Err("registration file uses an unknown version".into());
        }
        if !valid_id(&file.id) || file.id != stem {
            return Err("registration id does not match its file name".into());
        }
        if !valid_label(&file.name) {
            return Err("registration name is not valid".into());
        }
        if file.port < 1024 {
            return Err("registration port is not valid".into());
        }
        let key = STANDARD
            .decode(file.public_key.trim())
            .ok()
            .and_then(|key| <[u8; 32]>::try_from(key).ok())
            .ok_or("registration key is not an Ed25519 public key")?;
        Ok(Self {
            id: file.id,
            name: file.name.trim().to_owned(),
            port: file.port,
            pid: file.pid,
            public_key: key,
        })
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public_key)
    }
}

/// `%LOCALAPPDATA%\Phorminx\integrations`, the folder every app writes to.
/// It is the same for every Phorminx profile, so a test copy sees real apps.
pub fn default_folder() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(|base| PathBuf::from(base).join("Phorminx").join("integrations"))
}

/// Valid registration files whose process is still running. Broken, foreign
/// or stale files are skipped, never deleted: the folder belongs to the apps.
pub fn scan(folder: &Path, is_running: impl Fn(u32) -> bool) -> Vec<Manifest> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<Manifest> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                return None;
            }
            let stem = path.file_stem()?.to_str()?.to_owned();
            let meta = entry.metadata().ok()?;
            if !meta.is_file() || meta.len() > MANIFEST_LIMIT {
                return None;
            }
            let bytes = std::fs::read(&path).ok()?;
            Manifest::parse(&stem, &bytes).ok()
        })
        .filter(|manifest| is_running(manifest.pid))
        .collect();
    found.sort_by(|a, b| a.id.cmp(&b.id));
    found
}

pub fn process_running(pid: u32) -> bool {
    #[cfg(windows)]
    {
        phorminx_windows::process_is_running(pid)
    }
    #[cfg(not(windows))]
    {
        pid != 0
    }
}

// ---------------------------------------------------------------------------
// The HTTP contract

/// What a signed status answer says.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub locked: Option<bool>,
}

#[derive(Deserialize)]
struct StatusBody {
    #[serde(default)]
    v: Option<u32>,
    id: String,
    #[serde(flatten)]
    status: Status,
}

/// One entry an app offers for its launcher panel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionInfo {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub when: When,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum When {
    Locked,
    Unlocked,
    #[default]
    Always,
}

impl When {
    pub fn applies(self, locked: Option<bool>) -> bool {
        match (self, locked) {
            (When::Always, _) => true,
            (When::Locked, Some(locked)) => locked,
            (When::Unlocked, Some(locked)) => !locked,
            // An app without a lock state shows everything it lists.
            (_, None) => true,
        }
    }
}

/// A pairing the app has started; the user confirms `code` in the app.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PairStart {
    pub pair_id: String,
    pub code: String,
    pub expires_in: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PairPoll {
    Pending,
    Approved(String),
    Denied,
    Expired,
}

/// Why a request failed, in words the launcher toast can show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CallError {
    /// Nothing answered, or it answered too slowly.
    Unreachable,
    /// Something answered on the port but could not prove it is the app.
    NotVerified,
    /// The token was refused: the user must pair again.
    Unauthorized,
    Status(u16),
    Invalid,
}

impl CallError {
    pub fn notice(&self, app: &str) -> String {
        match self {
            CallError::Unreachable => format!("{app} is not answering."),
            CallError::NotVerified => {
                format!("{app} could not prove it is the app you paired. Nothing was sent.")
            }
            CallError::Unauthorized => {
                format!("{app} no longer accepts Phorminx. Pair again in Integrations.")
            }
            CallError::Status(400) => format!("{app} did not understand the request."),
            CallError::Status(403) => format!("{app} does not allow that from Phorminx."),
            CallError::Status(404) => format!("{app} no longer offers that."),
            CallError::Status(409) => format!("{app} cannot do that right now."),
            CallError::Status(413) => format!("{app} refused the request as too large."),
            CallError::Status(429) => format!("{app} asked to slow down. Try again shortly."),
            CallError::Status(503) => format!("{app} is not ready yet."),
            CallError::Status(code) => format!("{app} answered with an error ({code})."),
            CallError::Invalid => format!("{app} sent an answer Phorminx could not read."),
        }
    }
}

/// Talks to one registered app on loopback.
#[derive(Clone, Debug)]
pub struct Client {
    port: u16,
    public_key: [u8; 32],
    id: String,
}

impl Client {
    pub fn new(manifest: &Manifest) -> Self {
        Self {
            port: manifest.port,
            public_key: manifest.public_key,
            id: manifest.id.clone(),
        }
    }

    fn url(&self, path: &str) -> String {
        // Always loopback by construction: the file carries a port, never a host.
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// Asks for status with a fresh challenge and checks the signature. It
    /// never carries the token: the token goes only to a server that has just
    /// passed this check.
    pub fn status(&self, timeout: Duration) -> Result<Status, CallError> {
        let challenge = STANDARD.encode(random_bytes::<32>());
        let mut response = agent(timeout)
            .get(&self.url("/v1/status"))
            .header("X-Integration-Challenge", &challenge)
            .call()
            .map_err(|_| CallError::Unreachable)?;
        if response.status().as_u16() != 200 {
            return Err(CallError::NotVerified);
        }
        let signature = response
            .headers()
            .get("X-Integration-Signature")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| STANDARD.decode(value.trim()).ok())
            .ok_or(CallError::NotVerified)?;
        let body = read_body(&mut response)?;
        if !verify_status(&self.public_key, &challenge, &body, &signature) {
            return Err(CallError::NotVerified);
        }
        let parsed: StatusBody =
            serde_json::from_slice(&body).map_err(|_| CallError::NotVerified)?;
        if parsed.id != self.id || parsed.v.is_some_and(|v| v != 1) {
            return Err(CallError::NotVerified);
        }
        Ok(parsed.status)
    }

    /// The verified status, then the app's action list.
    pub fn actions(&self, token: &str) -> Result<(Status, Vec<ActionInfo>), CallError> {
        let status = self.status(REQUEST_TIMEOUT)?;
        let mut response = agent(REQUEST_TIMEOUT)
            .get(&self.url("/v1/actions"))
            .header("Authorization", &format!("Bearer {token}"))
            .call()
            .map_err(|_| CallError::Unreachable)?;
        check_status(response.status().as_u16())?;
        let body = read_body(&mut response)?;
        let actions = parse_actions(&body).ok_or(CallError::Invalid)?;
        Ok((status, actions))
    }

    pub fn pair_start(&self) -> Result<PairStart, CallError> {
        self.status(REQUEST_TIMEOUT)?;
        let mut response = agent(REQUEST_TIMEOUT)
            .post(&self.url("/v1/pair"))
            .header("Content-Type", "application/json")
            .send(br#"{"app":"phorminx","app_name":"Phorminx"}"#.as_slice())
            .map_err(|_| CallError::Unreachable)?;
        check_status(response.status().as_u16())?;
        let body = read_body(&mut response)?;
        let start: PairStart = serde_json::from_slice(&body).map_err(|_| CallError::Invalid)?;
        let id_ok = !start.pair_id.is_empty()
            && start.pair_id.len() <= 64
            && start
                .pair_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
        let code_ok = (4..=12).contains(&start.code.len())
            && start.code.bytes().all(|b| b.is_ascii_alphanumeric());
        if !id_ok || !code_ok {
            return Err(CallError::Invalid);
        }
        Ok(start)
    }

    pub fn pair_poll(&self, pair_id: &str) -> Result<PairPoll, CallError> {
        let mut response = agent(REQUEST_TIMEOUT)
            .get(&self.url(&format!("/v1/pair/{pair_id}")))
            .call()
            .map_err(|_| CallError::Unreachable)?;
        match response.status().as_u16() {
            202 => Ok(PairPoll::Pending),
            403 => Ok(PairPoll::Denied),
            404 | 410 => Ok(PairPoll::Expired),
            200 => {
                #[derive(Deserialize)]
                struct Granted {
                    token: String,
                }
                let body = read_body(&mut response)?;
                let granted: Granted =
                    serde_json::from_slice(&body).map_err(|_| CallError::Invalid)?;
                if !valid_token(&granted.token) {
                    return Err(CallError::Invalid);
                }
                Ok(PairPoll::Approved(granted.token))
            }
            code => Err(CallError::Status(code)),
        }
    }

    /// Fires one action: an empty POST with a fresh idempotency key.
    pub fn trigger(&self, token: &str, action: &str) -> Result<(), CallError> {
        if !valid_id(action) {
            return Err(CallError::Invalid);
        }
        self.status(REQUEST_TIMEOUT)?;
        let response = agent(REQUEST_TIMEOUT)
            .post(&self.url(&format!("/v1/trigger/{action}")))
            .header("Authorization", &format!("Bearer {token}"))
            .header("Idempotency-Key", &uuid_v4())
            .send_empty()
            .map_err(|_| CallError::Unreachable)?;
        check_status(response.status().as_u16())
    }

    /// Tells the app to forget the token. Best effort.
    pub fn unpair(&self, token: &str) -> Result<(), CallError> {
        self.status(REQUEST_TIMEOUT)?;
        let response = agent(REQUEST_TIMEOUT)
            .delete(&self.url("/v1/pair"))
            .header("Authorization", &format!("Bearer {token}"))
            .call()
            .map_err(|_| CallError::Unreachable)?;
        check_status(response.status().as_u16())
    }
}

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .max_idle_connections(0)
        .timeout_global(Some(timeout))
        .build()
        .new_agent()
}

fn read_body(response: &mut ureq::http::Response<ureq::Body>) -> Result<Vec<u8>, CallError> {
    response
        .body_mut()
        .with_config()
        .limit(RESPONSE_LIMIT)
        .read_to_vec()
        .map_err(|_| CallError::Invalid)
}

fn check_status(code: u16) -> Result<(), CallError> {
    match code {
        200..=299 => Ok(()),
        401 => Err(CallError::Unauthorized),
        code => Err(CallError::Status(code)),
    }
}

/// The exact bytes an app signs for a status answer.
pub fn status_signing_input(challenge: &str, body: &[u8]) -> Vec<u8> {
    let digest = Sha256::digest(body);
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("{SIGNING_CONTEXT}\n{challenge}\n{hex}").into_bytes()
}

fn verify_status(key: &[u8; 32], challenge: &str, body: &[u8], signature: &[u8]) -> bool {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&status_signing_input(challenge, body), signature)
        .is_ok()
}

fn parse_actions(body: &[u8]) -> Option<Vec<ActionInfo>> {
    let actions: Vec<ActionInfo> = serde_json::from_slice(body).ok()?;
    let mut seen = std::collections::HashSet::new();
    let actions: Vec<ActionInfo> = actions
        .into_iter()
        .filter(|a| valid_id(&a.id) && valid_label(&a.label) && seen.insert(a.id.clone()))
        .map(|a| ActionInfo {
            label: a.label.trim().to_owned(),
            ..a
        })
        .take(MAX_ACTIONS)
        .collect();
    Some(actions)
}

pub fn valid_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 32
        && bytes[0].is_ascii_lowercase() | bytes[0].is_ascii_digit()
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn valid_label(label: &str) -> bool {
    let label = label.trim();
    !label.is_empty() && label.chars().count() <= 40 && !label.chars().any(char::is_control)
}

fn valid_token(token: &str) -> bool {
    !token.is_empty() && token.len() <= MAX_TOKEN && token.bytes().all(|b| b.is_ascii_graphic())
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .expect("the system random source is available");
    bytes
}

fn uuid_v4() -> String {
    let mut b = random_bytes::<16>();
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

pub fn fingerprint(key: &[u8; 32]) -> String {
    let digest = Sha256::digest(key);
    digest[..8]
        .chunks(2)
        .map(|pair| format!("{:02X}{:02X}", pair[0], pair[1]))
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------
// What the user approved, kept in the profile folder

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedApp {
    pub id: String,
    pub name: String,
    /// The key the user paired with, base64. A different key means asking again.
    pub public_key: String,
    /// DPAPI ciphertext of the app's token.
    pub token: ProtectedSecret,
    /// Action ids the user agreed to show in the launcher.
    #[serde(default)]
    pub approved_actions: Vec<String>,
    /// The launcher key the user prefers (3-9).
    #[serde(default)]
    pub launcher_key: Option<u8>,
    #[serde(default = "enabled_default")]
    pub enabled: bool,
}

fn enabled_default() -> bool {
    true
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoreFile {
    #[serde(default)]
    pub apps: Vec<ApprovedApp>,
}

#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(profile_dir: &Path) -> Self {
        Self {
            path: profile_dir.join(STORE_FILE),
        }
    }

    pub fn load(&self) -> StoreFile {
        std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, file: &StoreFile) -> Result<(), String> {
        let bytes = serde_json::to_vec_pretty(file).map_err(|_| "Could not save integrations.")?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| "Could not save integrations.")?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|_| "Could not save integrations.")?;
        std::fs::rename(&temp, &self.path).map_err(|_| "Could not save integrations.".into())
    }
}

// ---------------------------------------------------------------------------
// The live picture, refreshed off the UI thread

/// How an app looks to the user right now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AppState {
    /// Registered and running, not paired yet.
    New,
    /// Waiting for the user to confirm the code in the app.
    Pairing,
    /// Paired, but the user has not approved its action list yet.
    ReviewActions,
    /// In the launcher.
    Ready,
    /// The app's key changed since pairing; its token is not used.
    KeyChanged,
    /// The app refused the token.
    PairAgain,
    /// Paired but not running, not answering, or failing the check.
    Offline,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AppView {
    pub id: String,
    pub name: String,
    pub state: AppState,
    pub port: Option<u16>,
    pub fingerprint: Option<String>,
    pub locked: Option<bool>,
    pub version: String,
    /// Everything the app lists, with whether the user approved each.
    pub actions: Vec<(ActionInfo, bool)>,
    pub pair_code: Option<String>,
    pub launcher_key: Option<u8>,
    pub enabled: bool,
    pub notice: String,
}

/// An app the launcher can show, with the actions that apply right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LauncherApp {
    pub id: String,
    pub name: String,
    pub preferred_key: Option<u8>,
    pub actions: Vec<ActionInfo>,
}

#[derive(Clone, Debug, Default)]
struct Live {
    manifest: Option<Manifest>,
    status: Option<Status>,
    actions: Vec<ActionInfo>,
    error: Option<CallError>,
    pairing: Option<String>,
    notice: String,
}

pub struct Service {
    folder: Option<PathBuf>,
    store: Store,
    live: Mutex<BTreeMap<String, Live>>,
    refreshing: Mutex<Option<Instant>>,
    background: Mutex<bool>,
    announced: Mutex<std::collections::HashSet<String>>,
    is_running: fn(u32) -> bool,
}

static GLOBAL: OnceLock<Arc<Service>> = OnceLock::new();

impl Service {
    pub fn new(folder: Option<PathBuf>, profile_dir: &Path, is_running: fn(u32) -> bool) -> Self {
        Self {
            folder,
            store: Store::new(profile_dir),
            live: Mutex::new(BTreeMap::new()),
            refreshing: Mutex::new(None),
            background: Mutex::new(false),
            announced: Mutex::new(std::collections::HashSet::new()),
            is_running,
        }
    }

    /// The process-wide service: the launcher and the main window share it.
    pub fn global(profile_dir: &Path) -> Arc<Service> {
        GLOBAL
            .get_or_init(|| Arc::new(Service::new(default_folder(), profile_dir, process_running)))
            .clone()
    }

    pub fn try_global() -> Option<Arc<Service>> {
        GLOBAL.get().cloned()
    }

    /// Checks the folder and the apps now and then every 15 seconds, so the
    /// launcher's view is current even before it first opens.
    pub fn start_background_refresh(self: &Arc<Self>) {
        let mut started = self.background.lock().unwrap_or_else(|e| e.into_inner());
        if *started {
            return;
        }
        *started = true;
        let service = Arc::downgrade(self);
        let _ = thread::Builder::new()
            .name("phorminx-integrations-watch".into())
            .spawn(move || {
                while let Some(service) = service.upgrade() {
                    service.refresh();
                    drop(service);
                    thread::sleep(Duration::from_secs(15));
                }
            });
    }

    /// Names of registered apps that are not paired yet and have not been
    /// announced before, for a one-time "wants to join" notice.
    pub fn take_new_arrivals(&self) -> Vec<String> {
        let views = self.views();
        let Ok(mut announced) = self.announced.lock() else {
            return Vec::new();
        };
        views
            .into_iter()
            .filter(|view| view.state == AppState::New && view.port.is_some())
            .filter(|view| announced.insert(view.id.clone()))
            .map(|view| view.name)
            .collect()
    }

    /// Starts a background refresh unless one is running. Never blocks.
    pub fn refresh_async(self: &Arc<Self>) {
        if let Ok(mut running) = self.refreshing.lock() {
            if running.is_some_and(|started| started.elapsed() < Duration::from_secs(5)) {
                return;
            }
            *running = Some(Instant::now());
        }
        let service = Arc::clone(self);
        let _ = thread::Builder::new()
            .name("phorminx-integrations".into())
            .spawn(move || {
                service.refresh();
                if let Ok(mut running) = service.refreshing.lock() {
                    *running = None;
                }
            });
    }

    /// Re-reads the folder and checks every registered app (in parallel, each
    /// limited to the status timeout).
    pub fn refresh(&self) {
        let manifests = self
            .folder
            .as_deref()
            .map(|folder| scan(folder, self.is_running))
            .unwrap_or_default();
        let store = self.store.load();
        let tokens: HashMap<String, (String, ProtectedSecret)> = store
            .apps
            .iter()
            .filter(|app| app.enabled)
            .map(|app| (app.id.clone(), (app.public_key.clone(), app.token.clone())))
            .collect();
        // Ok(status, Some(list)) replaces the cached list; Ok(status, None)
        // means the status proof passed but the list did not load, so the
        // last approved list (Lock first) stays in the launcher.
        type Checked = Result<(Status, Option<Vec<ActionInfo>>), CallError>;
        let results: Vec<(Manifest, Checked)> = thread::scope(|scope| {
            let handles: Vec<_> = manifests
                .iter()
                .map(|manifest| {
                    let paired = tokens
                        .get(&manifest.id)
                        .filter(|(key, _)| *key == STANDARD.encode(manifest.public_key));
                    let token = paired.and_then(|(_, token)| token.expose().ok());
                    scope.spawn(move || {
                        let client = Client::new(manifest);
                        let result = match token {
                            // A 401 from the action list is how a revoked
                            // token shows; it is asked only after the check.
                            Some(token) => client.status(STATUS_TIMEOUT).and_then(|status| {
                                match client.actions(token.as_str()) {
                                    Ok((_, actions)) => Ok((status, Some(actions))),
                                    Err(CallError::Unauthorized) => Err(CallError::Unauthorized),
                                    Err(_) => Ok((status, None)),
                                }
                            }),
                            None => client
                                .status(STATUS_TIMEOUT)
                                .map(|status| (status, Some(Vec::new()))),
                        };
                        (manifest.clone(), result)
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|handle| handle.join().ok())
                .collect()
        });
        let Ok(mut live) = self.live.lock() else {
            return;
        };
        let registered: Vec<String> = results.iter().map(|(m, _)| m.id.clone()).collect();
        live.retain(|id, entry| registered.contains(id) || entry.pairing.is_some());
        for (manifest, result) in results {
            let entry = live.entry(manifest.id.clone()).or_default();
            let key_changed = entry
                .manifest
                .as_ref()
                .is_some_and(|old| old.public_key != manifest.public_key);
            entry.manifest = Some(manifest);
            if key_changed {
                entry.pairing = None;
            }
            match result {
                Ok((status, actions)) => {
                    entry.status = Some(status);
                    if let Some(actions) = actions {
                        entry.actions = actions;
                    }
                    entry.error = None;
                }
                Err(error) => {
                    // A paired app that stops answering keeps its last list, so
                    // Lock stays available if the next check succeeds.
                    if error != CallError::Unauthorized {
                        entry.status = None;
                    }
                    entry.error = Some(error);
                }
            }
        }
    }

    fn view_of(&self, id: &str, live: &Live, approved: Option<&ApprovedApp>) -> AppView {
        let manifest = live.manifest.as_ref();
        let key_matches = match (manifest, approved) {
            (Some(manifest), Some(app)) => app.public_key == STANDARD.encode(manifest.public_key),
            _ => true,
        };
        let state = match (approved, manifest) {
            _ if live.pairing.is_some() => AppState::Pairing,
            (None, _) => AppState::New,
            (Some(_), _) if !key_matches => AppState::KeyChanged,
            (Some(_), None) => AppState::Offline,
            (Some(_), Some(_)) if live.error == Some(CallError::Unauthorized) => {
                AppState::PairAgain
            }
            (Some(_), Some(_)) if live.status.is_none() => AppState::Offline,
            (Some(app), Some(_)) => {
                if live
                    .actions
                    .iter()
                    .any(|action| !app.approved_actions.contains(&action.id))
                {
                    AppState::ReviewActions
                } else {
                    AppState::Ready
                }
            }
        };
        let approved_ids = approved
            .map(|app| app.approved_actions.clone())
            .unwrap_or_default();
        AppView {
            id: id.to_owned(),
            name: manifest
                .map(|m| m.name.clone())
                .or_else(|| approved.map(|a| a.name.clone()))
                .unwrap_or_else(|| id.to_owned()),
            state,
            port: manifest.map(|m| m.port),
            fingerprint: manifest.map(Manifest::fingerprint),
            locked: live.status.as_ref().and_then(|s| s.locked),
            version: live
                .status
                .as_ref()
                .map(|s| s.version.clone())
                .unwrap_or_default(),
            actions: live
                .actions
                .iter()
                .map(|action| (action.clone(), approved_ids.contains(&action.id)))
                .collect(),
            pair_code: live.pairing.clone(),
            launcher_key: approved.and_then(|a| a.launcher_key),
            enabled: approved.is_none_or(|a| a.enabled),
            notice: live.notice.clone(),
        }
    }

    /// Every app that is registered now or was approved before.
    pub fn views(&self) -> Vec<AppView> {
        let store = self.store.load();
        let Ok(live) = self.live.lock() else {
            return Vec::new();
        };
        let mut ids: Vec<String> = live.keys().cloned().collect();
        for app in &store.apps {
            if !ids.contains(&app.id) {
                ids.push(app.id.clone());
            }
        }
        ids.sort();
        let empty = Live::default();
        ids.iter()
            .map(|id| {
                self.view_of(
                    id,
                    live.get(id).unwrap_or(&empty),
                    store.apps.iter().find(|a| &a.id == id),
                )
            })
            .collect()
    }

    /// Apps ready for the launcher, from the last refresh (never blocks on
    /// the network). Only approved actions that apply now, Lock first.
    pub fn launcher_apps(&self) -> Vec<LauncherApp> {
        let store = self.store.load();
        let Ok(live) = self.live.lock() else {
            return Vec::new();
        };
        store
            .apps
            .iter()
            .filter(|app| app.enabled)
            .filter_map(|app| {
                let entry = live.get(&app.id)?;
                let manifest = entry.manifest.as_ref()?;
                if app.public_key != STANDARD.encode(manifest.public_key)
                    || entry.pairing.is_some()
                    || entry.error.is_some()
                {
                    return None;
                }
                let locked = entry.status.as_ref()?.locked;
                let mut actions: Vec<ActionInfo> = entry
                    .actions
                    .iter()
                    .filter(|a| app.approved_actions.contains(&a.id) && a.when.applies(locked))
                    .cloned()
                    .collect();
                actions.sort_by_key(|a| a.id != "lock");
                (!actions.is_empty()).then(|| LauncherApp {
                    id: app.id.clone(),
                    name: manifest.name.clone(),
                    preferred_key: app.launcher_key,
                    actions,
                })
            })
            .collect()
    }

    /// Every paired app with what each of its actions can do right now, for
    /// the launcher tree (from the last refresh; never blocks).
    pub fn catalog_apps(&self) -> Vec<crate::launcher_tree::CatalogApp> {
        use crate::launcher_tree::{CatalogAction, CatalogApp};
        let store = self.store.load();
        let Ok(live) = self.live.lock() else {
            return Vec::new();
        };
        let empty = Live::default();
        store
            .apps
            .iter()
            .map(|app| {
                let entry = live.get(&app.id).unwrap_or(&empty);
                let manifest = entry.manifest.as_ref();
                let unavailable = if !app.enabled {
                    Some("hidden in Integrations")
                } else if manifest.is_none() {
                    Some("not running")
                } else if manifest.is_some_and(|m| app.public_key != STANDARD.encode(m.public_key))
                {
                    Some("key changed")
                } else if entry.pairing.is_some() {
                    Some("pairing")
                } else if entry.error == Some(CallError::Unauthorized) {
                    Some("pair again")
                } else if entry.error.is_some() || entry.status.is_none() {
                    Some("not answering")
                } else {
                    None
                };
                let locked = entry.status.as_ref().and_then(|s| s.locked);
                CatalogApp {
                    id: app.id.clone(),
                    name: manifest.map_or_else(|| app.name.clone(), |m| m.name.clone()),
                    unavailable: unavailable.map(str::to_owned),
                    actions: entry
                        .actions
                        .iter()
                        .map(|action| CatalogAction {
                            id: action.id.clone(),
                            label: action.label.clone(),
                            approved: app.approved_actions.contains(&action.id),
                            when: action.when,
                            applies: action.when.applies(locked),
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// Paired apps with their approved actions (Lock first), for their
    /// default place on the launcher.
    pub fn placement_candidates(&self) -> Vec<crate::launcher_tree::NewApp> {
        let store = self.store.load();
        let live = self.live.lock().ok();
        store
            .apps
            .iter()
            .filter(|app| app.enabled)
            .map(|app| {
                let listed = live
                    .as_ref()
                    .and_then(|live| live.get(&app.id))
                    .map(|entry| entry.actions.clone())
                    .unwrap_or_default();
                let mut actions: Vec<(String, String)> = app
                    .approved_actions
                    .iter()
                    .map(|id| {
                        let label = listed
                            .iter()
                            .find(|a| &a.id == id)
                            .map_or_else(|| id.clone(), |a| a.label.clone());
                        (id.clone(), label)
                    })
                    .collect();
                actions.sort_by_key(|(id, _)| id != "lock");
                crate::launcher_tree::NewApp {
                    id: app.id.clone(),
                    name: app.name.clone(),
                    preferred_key: app.launcher_key,
                    actions,
                }
            })
            .collect()
    }

    fn manifest(&self, id: &str) -> Option<Manifest> {
        self.live.lock().ok()?.get(id)?.manifest.clone()
    }

    fn set_notice(&self, id: &str, notice: impl Into<String>) {
        if let Ok(mut live) = self.live.lock() {
            live.entry(id.to_owned()).or_default().notice = notice.into();
        }
    }

    /// Starts pairing; the code to show comes back at once and the wait for
    /// the user's confirmation in the app runs in the background.
    pub fn pair(self: &Arc<Self>, id: &str) -> Result<String, String> {
        let manifest = self
            .manifest(id)
            .ok_or("This app is not running. Start it and try again.")?;
        let client = Client::new(&manifest);
        let start = client.pair_start().map_err(|e| e.notice(&manifest.name))?;
        if let Ok(mut live) = self.live.lock() {
            let entry = live.entry(id.to_owned()).or_default();
            entry.pairing = Some(start.code.clone());
            entry.notice = String::new();
        }
        let service = Arc::clone(self);
        let code = start.code.clone();
        thread::Builder::new()
            .name("phorminx-integration-pair".into())
            .spawn(move || service.wait_for_pairing(&manifest, &start))
            .map_err(|_| "Pairing could not start.")?;
        Ok(code)
    }

    fn wait_for_pairing(&self, manifest: &Manifest, start: &PairStart) {
        let client = Client::new(manifest);
        let deadline = Instant::now() + Duration::from_secs(start.expires_in.clamp(10, 300));
        let outcome = loop {
            if Instant::now() > deadline {
                break Err("The code expired. Pair again.".to_owned());
            }
            let still_pairing = self
                .live
                .lock()
                .ok()
                .and_then(|live| live.get(&manifest.id).map(|e| e.pairing.is_some()))
                .unwrap_or(false);
            if !still_pairing {
                return;
            }
            match client.pair_poll(&start.pair_id) {
                Ok(PairPoll::Pending) => thread::sleep(Duration::from_secs(1)),
                Ok(PairPoll::Approved(token)) => break Ok(token),
                Ok(PairPoll::Denied) => break Err(format!("{} declined.", manifest.name)),
                Ok(PairPoll::Expired) => break Err("The code expired. Pair again.".to_owned()),
                Err(CallError::Unreachable) => thread::sleep(Duration::from_secs(1)),
                Err(error) => break Err(error.notice(&manifest.name)),
            }
        };
        let notice = match outcome.and_then(|token| self.store_pairing(manifest, &token)) {
            Ok(()) => {
                // Load the action list while the page still says "pairing", so
                // it never shows a paired app with nothing to review.
                self.refresh();
                "Paired. Review the actions below to add them to your launcher.".to_owned()
            }
            Err(error) => error,
        };
        if let Ok(mut live) = self.live.lock() {
            let entry = live.entry(manifest.id.clone()).or_default();
            entry.pairing = None;
            entry.notice = notice;
        }
    }

    fn store_pairing(&self, manifest: &Manifest, token: &str) -> Result<(), String> {
        let token = ProtectedSecret::protect(token)
            .map_err(|_| "The token could not be protected on this account.")?;
        let mut file = self.store.load();
        let previous = file.apps.iter().find(|a| a.id == manifest.id).cloned();
        file.apps.retain(|a| a.id != manifest.id);
        let same_key = previous
            .as_ref()
            .is_some_and(|p| p.public_key == STANDARD.encode(manifest.public_key));
        file.apps.push(ApprovedApp {
            id: manifest.id.clone(),
            name: manifest.name.clone(),
            public_key: STANDARD.encode(manifest.public_key),
            token,
            // A new key starts from nothing; re-pairing the same app keeps
            // what the user already approved.
            approved_actions: previous
                .as_ref()
                .filter(|_| same_key)
                .map(|p| p.approved_actions.clone())
                .unwrap_or_default(),
            launcher_key: previous.as_ref().and_then(|p| p.launcher_key),
            enabled: true,
        });
        self.store.save(&file)
    }

    pub fn cancel_pairing(&self, id: &str) {
        if let Ok(mut live) = self.live.lock()
            && let Some(entry) = live.get_mut(id)
        {
            entry.pairing = None;
        }
    }

    /// Approves exactly the actions the user saw.
    pub fn approve_actions(&self, id: &str, action_ids: &[String]) -> Result<(), String> {
        let listed: Vec<String> = self
            .live
            .lock()
            .map_err(|_| "Integrations are unavailable.")?
            .get(id)
            .map(|e| e.actions.iter().map(|a| a.id.clone()).collect())
            .unwrap_or_default();
        let mut file = self.store.load();
        let app = file
            .apps
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or("Pair this app first.")?;
        app.approved_actions = action_ids
            .iter()
            .filter(|id| listed.contains(id))
            .cloned()
            .collect();
        self.store.save(&file)?;
        self.set_notice(id, "");
        Ok(())
    }

    pub fn set_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        let mut file = self.store.load();
        let app = file
            .apps
            .iter_mut()
            .find(|a| a.id == id)
            .ok_or("Pair this app first.")?;
        app.enabled = enabled;
        self.store.save(&file)
    }

    /// Forgets the app and asks it to revoke the token (best effort; the token
    /// is deleted here whatever the app answers).
    pub fn remove(&self, id: &str) -> Result<(), String> {
        let mut file = self.store.load();
        let removed = file.apps.iter().find(|a| a.id == id).cloned();
        file.apps.retain(|a| a.id != id);
        self.store.save(&file)?;
        if let (Some(app), Some(manifest)) = (removed, self.manifest(id))
            && app.public_key == STANDARD.encode(manifest.public_key)
            && let Ok(token) = app.token.expose()
        {
            let _ = Client::new(&manifest).unpair(token.as_str());
        }
        if let Ok(mut live) = self.live.lock()
            && let Some(entry) = live.get_mut(id)
        {
            entry.actions.clear();
            entry.error = None;
            entry.notice = String::new();
        }
        Ok(())
    }

    /// Runs one approved action. Returns the line for the confirmation toast.
    pub fn trigger(&self, id: &str, action: &str) -> Result<String, String> {
        let file = self.store.load();
        let app = file
            .apps
            .iter()
            .find(|a| a.id == id && a.enabled)
            .ok_or("This app is no longer in your launcher.")?;
        if !app.approved_actions.iter().any(|a| a == action) {
            return Err("That action is not approved.".into());
        }
        let manifest = self
            .manifest(id)
            .ok_or_else(|| format!("{} is not running.", app.name))?;
        if app.public_key != STANDARD.encode(manifest.public_key) {
            return Err(format!(
                "{} has a new key. Pair again in Integrations.",
                manifest.name
            ));
        }
        let token = app
            .token
            .expose()
            .map_err(|_| "The token could not be opened on this account.")?;
        let label = self
            .live
            .lock()
            .ok()
            .and_then(|live| {
                live.get(id)?
                    .actions
                    .iter()
                    .find(|a| a.id == action)
                    .map(|a| a.label.clone())
            })
            .unwrap_or_else(|| action.to_owned());
        match Client::new(&manifest).trigger(token.as_str(), action) {
            Ok(()) => Ok(label),
            Err(error) => {
                if let Ok(mut live) = self.live.lock()
                    && let Some(entry) = live.get_mut(id)
                    && matches!(error, CallError::Unauthorized | CallError::NotVerified)
                {
                    entry.error = Some(error.clone());
                }
                Err(error.notice(&manifest.name))
            }
        }
    }
}

#[cfg(test)]
#[path = "integrations_tests.rs"]
mod tests;
