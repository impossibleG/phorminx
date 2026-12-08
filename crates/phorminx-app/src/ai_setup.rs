//! In-app setup for the AI link: whether each CLI is installed and signed in,
//! signing in through the CLI's own browser login, and installing a missing
//! CLI. Nothing here needs a terminal from the user: every process runs hidden
//! and is started by a click in Phorminx. See `docs/ADR-023-AI-LINK.md`.
//!
//! - Status: `claude auth status --json` (`--text` tells an expired login from
//!   none) and `codex login status`. A run that fails with an authentication
//!   error also marks the provider as needing a new sign-in.
//! - Sign in: `claude auth login --claudeai` or `codex login`. Both open the
//!   browser and exit once the sign-in finishes. Phorminx waits up to five
//!   minutes, can send a pasted code to the process, and stops only the
//!   process it started on cancel or timeout.
//! - Install: Windows Package Manager (`Anthropic.ClaudeCode`, `OpenAI.Codex`)
//!   when it is present, else Anthropic's official install script for Claude;
//!   Codex without winget gets its official download page.

use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::Serialize;

use crate::ai_link::{AiProvider, ProcessRunner, RunOutcome, RunRequest, Runner, SearchDirs};

/// How long a sign-in may wait for the browser before its process is stopped.
pub const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long an install may take.
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long one status command may take.
const STATUS_TIMEOUT: Duration = Duration::from_secs(20);
/// Output kept from a sign-in or install process.
const MAX_FLOW_OUTPUT: usize = 64 * 1024;

pub const CLAUDE_WINGET_ID: &str = "Anthropic.ClaudeCode";
pub const CODEX_WINGET_ID: &str = "OpenAI.Codex";
pub const CLAUDE_INSTALL_SCRIPT: &str = "https://claude.ai/install.ps1";
pub const CODEX_DOWNLOAD_PAGE: &str = "https://github.com/openai/codex/releases/latest";

// ---------------------------------------------------------------- status

/// Whether a provider can be used right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CliState {
    NotInstalled,
    SignedOut,
    /// It was signed in, but the sign-in ran out or was refused.
    Expired,
    Ready,
    /// The status could not be read; the link is tried as if it were ready.
    Unknown,
}

impl CliState {
    pub fn key(self) -> &'static str {
        match self {
            Self::NotInstalled => "not_installed",
            Self::SignedOut => "signed_out",
            Self::Expired => "expired",
            Self::Ready => "ready",
            Self::Unknown => "unknown",
        }
    }

    pub fn needs_sign_in(self) -> bool {
        matches!(self, Self::SignedOut | Self::Expired)
    }
}

/// The arguments of the status command. It never prompts.
pub fn status_args(provider: AiProvider) -> Vec<String> {
    match provider {
        AiProvider::Claude => vec!["auth".into(), "status".into(), "--json".into()],
        AiProvider::Codex => vec!["login".into(), "status".into()],
        AiProvider::Connected => Vec::new(),
    }
}

/// Reads `claude auth status --json`: `{"loggedIn": true|false, ...}`. The
/// command also exits with 1 when signed out.
pub fn parse_claude_status(success: bool, stdout: &str) -> CliState {
    let json = stdout
        .find('{')
        .and_then(|start| serde_json::from_str::<serde_json::Value>(stdout[start..].trim()).ok());
    match json
        .as_ref()
        .and_then(|value| value.get("loggedIn"))
        .and_then(serde_json::Value::as_bool)
    {
        Some(true) => CliState::Ready,
        Some(false) => CliState::SignedOut,
        None if success => CliState::Unknown,
        None if is_auth_error(stdout) => CliState::SignedOut,
        None => CliState::Unknown,
    }
}

/// `claude auth status --text` says `Login: Expired — log in again` for a
/// login that ran out.
pub fn claude_text_says_expired(text: &str) -> bool {
    text.lines()
        .any(|line| line.to_ascii_lowercase().contains("expired"))
}

/// Reads `codex login status`: `Logged in using ChatGPT` (exit 0) or
/// `Not logged in` (exit 1).
pub fn parse_codex_status(success: bool, output: &str) -> CliState {
    let lower = output.to_ascii_lowercase();
    if lower.contains("not logged in") || lower.contains("not signed in") {
        return CliState::SignedOut;
    }
    if success && lower.contains("logged in") {
        return CliState::Ready;
    }
    if !success && (is_auth_error(output) || lower.contains("log in") || lower.contains("login")) {
        return CliState::SignedOut;
    }
    CliState::Unknown
}

/// True when a failed run's output says the CLI is not (or no longer) signed in.
pub fn is_auth_error(output: &str) -> bool {
    const SIGNS: [&str; 18] = [
        "not logged in",
        "not signed in",
        "please run /login",
        "run claude auth login",
        "run `claude auth login`",
        "codex login",
        "oauth token has expired",
        "oauth session expired",
        "token has expired",
        "token expired",
        "session expired",
        "failed to authenticate",
        "authentication_error",
        "authentication failed",
        "invalid api key",
        "401 unauthorized",
        "refresh token",
        "please log in",
    ];
    let lower = output.to_ascii_lowercase();
    SIGNS.iter().any(|sign| lower.contains(sign)) || lower.contains("status 401")
}

/// The message shown in place of a run error that came from a lost sign-in.
pub fn sign_in_again_message(provider: AiProvider) -> String {
    format!("{} needs you to sign in again.", provider.label())
}

/// Runs the provider's status command (and, for Claude, the text form when it
/// is signed out) with `runner`.
pub fn check_status(provider: AiProvider, program: Option<&Path>, runner: &dyn Runner) -> CliState {
    let Some(program) = program else {
        return CliState::NotInstalled;
    };
    let never = AtomicBool::new(false);
    let run = |args: Vec<String>| {
        runner.run(
            &RunRequest {
                program: program.to_path_buf(),
                args,
                stdin: String::new(),
                cwd: std::env::temp_dir(),
                timeout: STATUS_TIMEOUT,
            },
            &never,
        )
    };
    let (success, output) = match run(status_args(provider)) {
        RunOutcome::Finished {
            success,
            stdout,
            stderr,
        } => (success, format!("{stdout}\n{stderr}")),
        RunOutcome::FailedToStart(_) if !program.is_file() => return CliState::NotInstalled,
        _ => return CliState::Unknown,
    };
    match provider {
        AiProvider::Claude => {
            let state = parse_claude_status(success, &output);
            if state != CliState::SignedOut {
                return state;
            }
            match run(vec!["auth".into(), "status".into(), "--text".into()]) {
                RunOutcome::Finished { stdout, stderr, .. }
                    if claude_text_says_expired(&format!("{stdout}\n{stderr}")) =>
                {
                    CliState::Expired
                }
                _ => CliState::SignedOut,
            }
        }
        AiProvider::Codex => parse_codex_status(success, &output),
        AiProvider::Connected => CliState::Unknown,
    }
}

// ---------------------------------------------------------------- processes

/// A process started for a sign-in or an install.
pub trait FlowChild: Send {
    /// `Some(success)` once it exited.
    fn try_wait(&mut self) -> Option<bool>;
    /// Stops this process only.
    fn kill(&mut self);
    /// Writes one line to its stdin.
    fn write_line(&mut self, text: &str) -> Result<(), String>;
    /// Output printed since the last call.
    fn take_output(&mut self) -> String;
}

/// Starts flow processes. The real one starts hidden processes; tests use a fake.
pub trait Spawner: Send + Sync {
    fn spawn(&self, program: &Path, args: &[String]) -> Result<Box<dyn FlowChild>, String>;
}

pub struct ProcessSpawner;

struct ProcessChild {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    output: Arc<Mutex<String>>,
}

impl Spawner for ProcessSpawner {
    fn spawn(&self, program: &Path, args: &[String]) -> Result<Box<dyn FlowChild>, String> {
        let mut command = Command::new(program);
        command
            .args(args)
            .current_dir(std::env::temp_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env_remove("CLAUDECODE")
            .env_remove("CLAUDE_CODE_ENTRYPOINT");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        let output = Arc::new(Mutex::new(String::new()));
        for pipe in [
            child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            let output = Arc::clone(&output);
            let _ = thread::Builder::new()
                .name("phorminx-ai-setup-output".into())
                .spawn(move || collect_output(pipe, &output));
        }
        let stdin = child.stdin.take();
        Ok(Box::new(ProcessChild {
            child,
            stdin,
            output,
        }))
    }
}

fn collect_output(mut pipe: Box<dyn Read + Send>, output: &Mutex<String>) {
    let mut buffer = [0u8; 4096];
    while let Ok(read) = pipe.read(&mut buffer) {
        if read == 0 {
            break;
        }
        if let Ok(mut kept) = output.lock()
            && kept.len() < MAX_FLOW_OUTPUT
        {
            kept.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
    }
}

impl FlowChild for ProcessChild {
    fn try_wait(&mut self) -> Option<bool> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.success()),
            Ok(None) => None,
            Err(_) => Some(false),
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn write_line(&mut self, text: &str) -> Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or("The sign-in is not waiting for a code.")?;
        stdin
            .write_all(format!("{}\n", text.trim()).as_bytes())
            .and_then(|()| stdin.flush())
            .map_err(|_| "The code could not be sent.".into())
    }

    fn take_output(&mut self) -> String {
        self.output
            .lock()
            .map(|mut kept| std::mem::take(&mut *kept))
            .unwrap_or_default()
    }
}

/// How a flow process ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FlowEnd {
    Exited(bool),
    Cancelled,
    TimedOut,
}

/// Waits for `child`, passing typed input to it and its output to `on_output`.
/// Only `child` is stopped, on cancel or timeout.
pub fn drive_flow(
    child: &mut dyn FlowChild,
    timeout: Duration,
    poll: Duration,
    cancel: &AtomicBool,
    input: &mpsc::Receiver<String>,
    mut on_output: impl FnMut(&str),
) -> FlowEnd {
    let started = Instant::now();
    loop {
        let printed = child.take_output();
        if !printed.is_empty() {
            on_output(&printed);
        }
        if let Some(success) = child.try_wait() {
            // The last lines may arrive just after the exit.
            let printed = child.take_output();
            if !printed.is_empty() {
                on_output(&printed);
            }
            return FlowEnd::Exited(success);
        }
        if cancel.load(Ordering::SeqCst) {
            child.kill();
            return FlowEnd::Cancelled;
        }
        if started.elapsed() >= timeout {
            child.kill();
            return FlowEnd::TimedOut;
        }
        for line in input.try_iter() {
            let _ = child.write_line(&line);
        }
        thread::sleep(poll);
    }
}

/// The sign-in command of a provider.
pub fn login_args(provider: AiProvider) -> Vec<String> {
    match provider {
        AiProvider::Claude => vec!["auth".into(), "login".into(), "--claudeai".into()],
        AiProvider::Codex => vec!["login".into()],
        AiProvider::Connected => Vec::new(),
    }
}

/// The first sign-in page link the CLI printed, when it is one of the
/// providers' own sign-in hosts.
pub fn sign_in_url(output: &str) -> Option<String> {
    const HOSTS: [&str; 5] = [
        "claude.ai",
        "claude.com",
        "anthropic.com",
        "openai.com",
        "chatgpt.com",
    ];
    output
        .split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '<' || c == '>')
        .filter(|word| word.starts_with("https://"))
        .filter_map(|word| url::Url::parse(word.trim_end_matches(['.', ',', ')'])).ok())
        .find(|url| {
            url.host_str().is_some_and(|host| {
                HOSTS
                    .iter()
                    .any(|allowed| host == *allowed || host.ends_with(&format!(".{allowed}")))
            })
        })
        .map(String::from)
}

/// The last line of progress a process printed, without progress-bar redraws.
pub fn last_progress_line(output: &str) -> Option<String> {
    output
        .split(['\n', '\r'])
        .map(|line| {
            line.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_owned()
        })
        .rfind(|line| line.chars().any(char::is_alphanumeric))
        .map(|line| line.chars().take(160).collect())
}

// ---------------------------------------------------------------- install

/// How a missing CLI gets installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallMethod {
    /// Run `program args` hidden.
    Run { program: PathBuf, args: Vec<String> },
    /// No method without a terminal: open this official page instead.
    OpenPage(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallPlan {
    pub provider: AiProvider,
    pub method: InstallMethod,
    /// What will be installed and from where, shown before anything runs.
    pub summary: String,
}

/// Tools that can install the CLIs on this computer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct InstallTools {
    pub winget: Option<PathBuf>,
    pub powershell: Option<PathBuf>,
}

impl InstallTools {
    pub fn detect(dirs: &SearchDirs) -> Self {
        let on_path = |exe: &str| {
            dirs.path
                .iter()
                .map(|dir| dir.join(exe))
                .find(|path| path.is_file())
        };
        let winget = on_path("winget.exe").or_else(|| {
            // An app execution alias: a reparse point that `is_file` may not
            // follow, so only its presence is checked.
            dirs.local_app_data
                .as_ref()
                .map(|root| {
                    root.join("Microsoft")
                        .join("WindowsApps")
                        .join("winget.exe")
                })
                .filter(|path| path.symlink_metadata().is_ok())
        });
        let powershell = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .map(|root| {
                root.join("System32")
                    .join("WindowsPowerShell")
                    .join("v1.0")
                    .join("powershell.exe")
            })
            .filter(|path| path.is_file())
            .or_else(|| on_path("powershell.exe"));
        Self { winget, powershell }
    }
}

/// Picks the install method: winget first, then the vendor's own installer.
pub fn install_plan(provider: AiProvider, tools: &InstallTools) -> InstallPlan {
    if provider == AiProvider::Connected {
        return InstallPlan {
            provider,
            method: InstallMethod::OpenPage(String::new()),
            summary: "Your AI needs nothing installed by Phorminx.".into(),
        };
    }
    let (id, name, source) = match provider {
        AiProvider::Claude => (
            CLAUDE_WINGET_ID,
            "Claude Code",
            "downloads.claude.ai (Anthropic)",
        ),
        AiProvider::Codex | AiProvider::Connected => (
            CODEX_WINGET_ID,
            "the Codex CLI",
            "github.com/openai/codex (OpenAI)",
        ),
    };
    if let Some(winget) = &tools.winget {
        return InstallPlan {
            provider,
            method: InstallMethod::Run {
                program: winget.clone(),
                args: [
                    "install",
                    "--id",
                    id,
                    "--exact",
                    "--source",
                    "winget",
                    "--silent",
                    "--disable-interactivity",
                    "--accept-package-agreements",
                    "--accept-source-agreements",
                ]
                .iter()
                .map(|arg| (*arg).to_owned())
                .collect(),
            },
            summary: format!(
                "Phorminx will install {name} (package {id}) with Windows Package Manager \
                 (winget). The program is downloaded from {source}. Installing accepts the \
                 package's license. This can take a few minutes."
            ),
        };
    }
    match (provider, &tools.powershell) {
        (AiProvider::Claude, Some(powershell)) => InstallPlan {
            provider,
            method: InstallMethod::Run {
                program: powershell.clone(),
                args: vec![
                    "-NoProfile".into(),
                    "-NonInteractive".into(),
                    "-ExecutionPolicy".into(),
                    "Bypass".into(),
                    "-Command".into(),
                    format!("irm {CLAUDE_INSTALL_SCRIPT} | iex"),
                ],
            },
            summary: format!(
                "Phorminx will install Claude Code with Anthropic's official installer from \
                 {CLAUDE_INSTALL_SCRIPT}. It installs into your user folder. This can take a \
                 few minutes."
            ),
        },
        (AiProvider::Claude, None) => InstallPlan {
            provider,
            method: InstallMethod::OpenPage("https://claude.com/product/claude-code".into()),
            summary: "This computer has neither Windows Package Manager nor PowerShell, so \
                      Phorminx cannot install Claude Code by itself. It will open the official \
                      Claude Code page."
                .into(),
        },
        (AiProvider::Codex | AiProvider::Connected, _) => InstallPlan {
            provider,
            method: InstallMethod::OpenPage(CODEX_DOWNLOAD_PAGE.into()),
            summary: format!(
                "This computer does not have Windows Package Manager (winget), so Phorminx \
                 cannot install the Codex CLI by itself. It will open the official download \
                 page, {CODEX_DOWNLOAD_PAGE}. You can also install the ChatGPT Codex app."
            ),
        },
    }
}

/// Opens one of the fixed official https pages, or a sign-in link that passed
/// [`sign_in_url`], in the default browser.
fn open_page(url: &str) -> Result<(), String> {
    if !url.starts_with("https://") {
        return Err("Only https pages are opened.".into());
    }
    let mut command = Command::new("rundll32.exe");
    command.args(["url.dll,FileProtocolHandler", url]);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000);
    }
    command
        .spawn()
        .map(|_| ())
        .map_err(|_| "Windows could not open the page.".into())
}

// ---------------------------------------------------------------- the manager

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    SignIn,
    Install,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskPhase {
    Running,
    Succeeded,
    Failed,
}

struct Task {
    id: u64,
    provider: AiProvider,
    kind: TaskKind,
    phase: TaskPhase,
    message: String,
    url: Option<String>,
    cancel: Arc<AtomicBool>,
    input: mpsc::Sender<String>,
}

#[derive(Default)]
struct State {
    status: [Option<CliState>; 2],
    checking: bool,
    task: Option<Task>,
    next_task: u64,
}

fn slot(provider: AiProvider) -> usize {
    match provider {
        AiProvider::Claude => 0,
        // Never stored: "Your AI" has no CLI status (`handle` refuses it).
        AiProvider::Codex | AiProvider::Connected => 1,
    }
}

/// What the pages show.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetupView {
    pub providers: Vec<ProviderStatusView>,
    pub checking: bool,
    pub task: Option<TaskView>,
    /// Set by `install_plan`: what will be installed, for the one confirm.
    pub plan: Option<PlanView>,
    /// "Your AI": the local endpoint and the AI connected to it.
    pub connect: crate::ai_connect::ConnectView,
    /// Set by `connect`: the text to paste into the AI.
    pub instructions: Option<String>,
    /// Set by `connect`: the instructions are on the clipboard.
    pub copied: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatusView {
    pub key: String,
    pub label: String,
    /// The program's name: "Claude Code" or "Codex".
    pub product: String,
    /// `not_installed`, `signed_out`, `expired`, `ready`, `unknown`, or
    /// `checking` before the first check finished.
    pub state: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskView {
    pub provider: String,
    /// `sign_in` or `install`.
    pub kind: String,
    /// `running`, `succeeded` or `failed`.
    pub phase: String,
    pub message: String,
    /// The sign-in page, for when the browser did not open.
    pub url: Option<String>,
    /// The sign-in can take a code pasted from the browser.
    pub accepts_code: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlanView {
    pub provider: String,
    pub summary: String,
    /// False when the plan only opens a page.
    pub installs: bool,
}

pub fn product_name(provider: AiProvider) -> &'static str {
    match provider {
        AiProvider::Claude => "Claude Code",
        AiProvider::Codex => "Codex",
        AiProvider::Connected => "Your AI",
    }
}

type Locate = dyn Fn(AiProvider) -> Option<PathBuf> + Send + Sync;

/// Keeps the cached status and the one sign-in or install that may run.
pub struct AiSetup {
    state: Arc<Mutex<State>>,
    runner: Arc<dyn Runner>,
    spawner: Arc<dyn Spawner>,
    locate: Arc<Locate>,
    tools: Arc<dyn Fn() -> InstallTools + Send + Sync>,
    login_timeout: Duration,
    install_timeout: Duration,
    poll: Duration,
}

static GLOBAL: OnceLock<AiSetup> = OnceLock::new();

/// The setup shared by the meeting companion and the investigations page.
pub fn global() -> &'static AiSetup {
    GLOBAL.get_or_init(|| {
        AiSetup::new(
            Arc::new(ProcessRunner),
            Arc::new(ProcessSpawner),
            Arc::new(|provider| crate::ai_link::find_cli(provider, &SearchDirs::from_env())),
            Arc::new(|| InstallTools::detect(&SearchDirs::from_env())),
        )
    })
}

impl AiSetup {
    pub fn new(
        runner: Arc<dyn Runner>,
        spawner: Arc<dyn Spawner>,
        locate: Arc<Locate>,
        tools: Arc<dyn Fn() -> InstallTools + Send + Sync>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            runner,
            spawner,
            locate,
            tools,
            login_timeout: LOGIN_TIMEOUT,
            install_timeout: INSTALL_TIMEOUT,
            poll: Duration::from_millis(200),
        }
    }

    /// Shorter waits, for tests.
    pub fn with_timing(mut self, login: Duration, install: Duration, poll: Duration) -> Self {
        self.login_timeout = login;
        self.install_timeout = install;
        self.poll = poll;
        self
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    pub fn view(&self) -> SetupView {
        let connect = crate::ai_connect::global().view();
        let state = self.lock();
        let mut providers: Vec<ProviderStatusView> = AiProvider::ALL
                .into_iter()
                .map(|provider| ProviderStatusView {
                    key: provider.key().into(),
                    label: provider.label().into(),
                    product: product_name(provider).into(),
                    state: state.status[slot(provider)]
                        .map(CliState::key)
                        .unwrap_or("checking")
                        .into(),
                })
                .collect();
        // "Your AI" is ready while an AI is connected; `waiting` while the
        // endpoint is open and nobody connected yet; `off` before that.
        providers.push(ProviderStatusView {
            key: AiProvider::Connected.key().into(),
            label: if connect.connected {
                connect.name.clone()
            } else {
                crate::ai_connect::DEFAULT_NAME.into()
            },
            product: product_name(AiProvider::Connected).into(),
            state: if connect.connected {
                "ready"
            } else if connect.on {
                "waiting"
            } else {
                "off"
            }
            .into(),
        });
        SetupView {
            providers,
            connect,
            instructions: None,
            copied: false,
            checking: state.checking,
            task: state.task.as_ref().map(|task| TaskView {
                provider: task.provider.key().into(),
                kind: match task.kind {
                    TaskKind::SignIn => "sign_in",
                    TaskKind::Install => "install",
                }
                .into(),
                phase: match task.phase {
                    TaskPhase::Running => "running",
                    TaskPhase::Succeeded => "succeeded",
                    TaskPhase::Failed => "failed",
                }
                .into(),
                message: task.message.clone(),
                url: task.url.clone(),
                accepts_code: task.kind == TaskKind::SignIn
                    && task.phase == TaskPhase::Running
                    && task.provider == AiProvider::Claude,
            }),
            plan: None,
        }
    }

    /// The cached status, or `None` before the first check.
    pub fn status(&self, provider: AiProvider) -> Option<CliState> {
        self.lock().status[slot(provider)]
    }

    /// Checks both providers now, on this thread.
    pub fn check_now(&self) {
        for provider in AiProvider::ALL {
            let state = check_status(
                provider,
                (self.locate)(provider).as_deref(),
                self.runner.as_ref(),
            );
            self.lock().status[slot(provider)] = Some(state);
        }
    }

    /// Checks both providers in the background; the view says `checking`
    /// until it is done. A check already running is not started twice.
    pub fn refresh(&'static self) -> SetupView {
        {
            let mut state = self.lock();
            if state.checking {
                drop(state);
                return self.view();
            }
            state.checking = true;
        }
        let started = thread::Builder::new()
            .name("phorminx-ai-setup-status".into())
            .spawn(move || {
                self.check_now();
                self.lock().checking = false;
            });
        if started.is_err() {
            self.lock().checking = false;
        }
        self.view()
    }

    /// Checks once in the background when nothing was checked yet.
    pub fn ensure_checked(&'static self) -> SetupView {
        let fresh = {
            let state = self.lock();
            state.status.iter().all(Option::is_none) && !state.checking
        };
        if fresh { self.refresh() } else { self.view() }
    }

    /// A run failed because of the sign-in: show Sign in for this provider.
    pub fn mark_auth_failed(&self, provider: AiProvider) {
        self.lock().status[slot(provider)] = Some(CliState::Expired);
    }

    fn begin(
        &self,
        provider: AiProvider,
        kind: TaskKind,
        message: String,
    ) -> Result<(u64, Arc<AtomicBool>, mpsc::Receiver<String>), String> {
        let mut state = self.lock();
        if let Some(task) = &state.task
            && task.phase == TaskPhase::Running
        {
            return Err(match task.kind {
                TaskKind::SignIn => "A sign-in is already in progress.".into(),
                TaskKind::Install => "An install is already in progress.".into(),
            });
        }
        state.next_task += 1;
        let id = state.next_task;
        let cancel = Arc::new(AtomicBool::new(false));
        let (input, receiver) = mpsc::channel();
        state.task = Some(Task {
            id,
            provider,
            kind,
            phase: TaskPhase::Running,
            message,
            url: None,
            cancel: Arc::clone(&cancel),
            input,
        });
        Ok((id, cancel, receiver))
    }

    fn update_task(&self, id: u64, change: impl FnOnce(&mut Task)) {
        if let Some(task) = self.lock().task.as_mut().filter(|task| task.id == id) {
            change(task);
        }
    }

    /// Starts the CLI's own sign-in, which opens the browser, and waits for it
    /// in the background.
    pub fn sign_in(self: &Arc<Self>, provider: AiProvider) -> Result<SetupView, String> {
        self.start_sign_in(provider, {
            let this = Arc::clone(self);
            move |work| {
                thread::Builder::new()
                    .name("phorminx-ai-setup-sign-in".into())
                    .spawn(move || work(this.as_ref()))
                    .map(|_| ())
                    .map_err(|_| "The sign-in could not start.".to_owned())
            }
        })
    }

    /// The same as [`sign_in`] for the shared `'static` setup.
    pub fn sign_in_static(&'static self, provider: AiProvider) -> Result<SetupView, String> {
        self.start_sign_in(provider, move |work| {
            thread::Builder::new()
                .name("phorminx-ai-setup-sign-in".into())
                .spawn(move || work(self))
                .map(|_| ())
                .map_err(|_| "The sign-in could not start.".to_owned())
        })
    }

    fn start_sign_in(
        &self,
        provider: AiProvider,
        spawn_worker: impl FnOnce(Box<dyn FnOnce(&AiSetup) + Send>) -> Result<(), String>,
    ) -> Result<SetupView, String> {
        let program = (self.locate)(provider).ok_or_else(|| {
            format!(
                "{} is not installed on this computer.",
                product_name(provider)
            )
        })?;
        let (id, cancel, input) = self.begin(
            provider,
            TaskKind::SignIn,
            "Finish signing in in your browser…".into(),
        )?;
        let child = match self.spawner.spawn(&program, &login_args(provider)) {
            Ok(child) => child,
            Err(error) => {
                self.update_task(id, |task| {
                    task.phase = TaskPhase::Failed;
                    task.message = format!("The sign-in could not start ({error}).");
                });
                return Ok(self.view());
            }
        };
        let work: Box<dyn FnOnce(&AiSetup) + Send> = Box::new(move |setup: &AiSetup| {
            setup.finish_sign_in(id, provider, program, child, &cancel, &input)
        });
        if let Err(error) = spawn_worker(work) {
            self.update_task(id, |task| {
                task.phase = TaskPhase::Failed;
                task.message = error;
            });
        }
        Ok(self.view())
    }

    fn finish_sign_in(
        &self,
        id: u64,
        provider: AiProvider,
        program: PathBuf,
        mut child: Box<dyn FlowChild>,
        cancel: &AtomicBool,
        input: &mpsc::Receiver<String>,
    ) {
        let mut printed = String::new();
        let end = drive_flow(
            child.as_mut(),
            self.login_timeout,
            self.poll,
            cancel,
            input,
            |text| {
                printed.push_str(text);
                if let Some(url) = sign_in_url(&printed) {
                    self.update_task(id, |task| task.url = Some(url));
                }
            },
        );
        let label = provider.label();
        let state = check_status(provider, Some(program.as_path()), self.runner.as_ref());
        self.lock().status[slot(provider)] = Some(state);
        let (phase, message) = match end {
            FlowEnd::Cancelled => (TaskPhase::Failed, "Sign-in cancelled.".to_owned()),
            FlowEnd::TimedOut => (
                TaskPhase::Failed,
                format!(
                    "The sign-in did not finish within {} minutes and was stopped.",
                    self.login_timeout.as_secs().div_ceil(60)
                ),
            ),
            FlowEnd::Exited(_) if matches!(state, CliState::Ready | CliState::Unknown) => {
                (TaskPhase::Succeeded, format!("Signed in to {label}."))
            }
            FlowEnd::Exited(_) => {
                let detail = last_progress_line(&printed).unwrap_or_default();
                (
                    TaskPhase::Failed,
                    if detail.is_empty() {
                        format!("{label} is still not signed in.")
                    } else {
                        format!("{label} is still not signed in: {detail}")
                    },
                )
            }
        };
        self.update_task(id, |task| {
            task.phase = phase;
            task.message = message;
        });
    }

    /// Stops the running sign-in's process.
    pub fn cancel(&self) {
        if let Some(task) = self.lock().task.as_ref()
            && task.phase == TaskPhase::Running
            && task.kind == TaskKind::SignIn
        {
            task.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Sends a code pasted from the browser to the running sign-in.
    pub fn send_code(&self, code: &str) -> Result<(), String> {
        let code = code.trim();
        if code.is_empty() || code.len() > 2048 || code.contains(['\n', '\r']) {
            return Err("Paste the code from the sign-in page.".into());
        }
        let state = self.lock();
        let task = state
            .task
            .as_ref()
            .filter(|task| task.phase == TaskPhase::Running && task.kind == TaskKind::SignIn)
            .ok_or("No sign-in is waiting for a code.")?;
        task.input
            .send(code.to_owned())
            .map_err(|_| "The sign-in already ended.".into())
    }

    /// Clears a finished sign-in or install from the view.
    pub fn dismiss(&self) {
        let mut state = self.lock();
        if state
            .task
            .as_ref()
            .is_some_and(|task| task.phase != TaskPhase::Running)
        {
            state.task = None;
        }
    }

    pub fn plan(&self, provider: AiProvider) -> InstallPlan {
        install_plan(provider, &(self.tools)())
    }

    /// The view with the install plan, for the confirm.
    pub fn plan_view(&self, provider: AiProvider) -> SetupView {
        let plan = self.plan(provider);
        let mut view = self.view();
        view.plan = Some(PlanView {
            provider: provider.key().into(),
            installs: matches!(plan.method, InstallMethod::Run { .. }),
            summary: plan.summary,
        });
        view
    }

    /// Installs the CLI after the user confirmed the plan, in the background.
    pub fn install(&'static self, provider: AiProvider) -> Result<SetupView, String> {
        self.start_install(provider, move |work| {
            thread::Builder::new()
                .name("phorminx-ai-setup-install".into())
                .spawn(move || work(self))
                .map(|_| ())
                .map_err(|_| "The install could not start.".to_owned())
        })
    }

    /// [`install`] for a setup owned by an `Arc` (tests).
    pub fn install_arc(self: &Arc<Self>, provider: AiProvider) -> Result<SetupView, String> {
        let this = Arc::clone(self);
        self.start_install(provider, move |work| {
            thread::Builder::new()
                .spawn(move || work(this.as_ref()))
                .map(|_| ())
                .map_err(|_| "The install could not start.".to_owned())
        })
    }

    fn start_install(
        &self,
        provider: AiProvider,
        spawn_worker: impl FnOnce(Box<dyn FnOnce(&AiSetup) + Send>) -> Result<(), String>,
    ) -> Result<SetupView, String> {
        let plan = self.plan(provider);
        let name = product_name(provider);
        let (program, args) = match plan.method {
            InstallMethod::OpenPage(url) => {
                open_page(&url)?;
                return Ok(self.view());
            }
            InstallMethod::Run { program, args } => (program, args),
        };
        let (id, cancel, input) =
            self.begin(provider, TaskKind::Install, format!("Installing {name}…"))?;
        let child = match self.spawner.spawn(&program, &args) {
            Ok(child) => child,
            Err(error) => {
                self.update_task(id, |task| {
                    task.phase = TaskPhase::Failed;
                    task.message = format!("The installer could not start ({error}).");
                });
                return Ok(self.view());
            }
        };
        let work: Box<dyn FnOnce(&AiSetup) + Send> = Box::new(move |setup: &AiSetup| {
            setup.finish_install(id, provider, child, &cancel, &input);
        });
        if let Err(error) = spawn_worker(work) {
            self.update_task(id, |task| {
                task.phase = TaskPhase::Failed;
                task.message = error;
            });
        }
        Ok(self.view())
    }

    fn finish_install(
        &self,
        id: u64,
        provider: AiProvider,
        mut child: Box<dyn FlowChild>,
        cancel: &AtomicBool,
        input: &mpsc::Receiver<String>,
    ) {
        let name = product_name(provider);
        let mut printed = String::new();
        let end = drive_flow(
            child.as_mut(),
            self.install_timeout,
            self.poll,
            cancel,
            input,
            |text| {
                printed.push_str(text);
                if let Some(line) = last_progress_line(text) {
                    self.update_task(id, |task| {
                        task.message = format!("Installing {name}… {line}")
                    });
                }
            },
        );
        let program = (self.locate)(provider);
        let state = check_status(provider, program.as_deref(), self.runner.as_ref());
        self.lock().status[slot(provider)] = Some(state);
        let detail = last_progress_line(&printed).unwrap_or_default();
        let (phase, message) = match (end, state) {
            (_, state) if state != CliState::NotInstalled => (
                TaskPhase::Succeeded,
                if state.needs_sign_in() {
                    format!(
                        "{name} is installed. Sign in to {} to use it.",
                        provider.label()
                    )
                } else {
                    format!("{name} is installed.")
                },
            ),
            (FlowEnd::TimedOut, _) => (
                TaskPhase::Failed,
                format!("The install of {name} took too long and was stopped."),
            ),
            (FlowEnd::Cancelled, _) => (TaskPhase::Failed, "Install cancelled.".into()),
            (FlowEnd::Exited(true), _) => (
                TaskPhase::Failed,
                format!(
                    "The installer finished, but Phorminx cannot find {name} yet. Restart \
                     Phorminx and try again."
                ),
            ),
            (FlowEnd::Exited(false), _) => (
                TaskPhase::Failed,
                if detail.is_empty() {
                    format!("{name} could not be installed.")
                } else {
                    format!("{name} could not be installed: {detail}")
                },
            ),
        };
        self.update_task(id, |task| {
            task.phase = phase;
            task.message = message;
        });
    }

    /// Opens the sign-in page the running sign-in printed.
    pub fn open_sign_in_page(&self) -> Result<(), String> {
        let url = self
            .lock()
            .task
            .as_ref()
            .and_then(|task| task.url.clone())
            .ok_or("There is no sign-in page to open.")?;
        open_page(&url)
    }
}

/// One call from a page: `status`, `refresh`, `sign_in`, `cancel`, `code`,
/// `open_sign_in_page`, `install_plan`, `install` or `dismiss`.
pub fn handle(
    setup: &'static AiSetup,
    action: &str,
    provider: Option<&str>,
    text: Option<&str>,
) -> Result<SetupView, String> {
    let provider = || {
        provider
            .and_then(AiProvider::parse)
            .filter(|provider| *provider != AiProvider::Connected)
            .ok_or_else(|| "Choose Claude or ChatGPT.".to_owned())
    };
    let hub = crate::ai_connect::global();
    match action {
        // "Your AI": open the endpoint and copy the instructions.
        "connect" => {
            let instructions = hub.instructions()?;
            let copied = arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.set_text(instructions.clone()))
                .is_ok();
            let mut view = setup.view();
            view.instructions = Some(instructions);
            view.copied = copied;
            Ok(view)
        }
        "disconnect" => {
            hub.disconnect();
            Ok(setup.view())
        }
        "connect_off" => {
            hub.turn_off();
            Ok(setup.view())
        }
        "status" => Ok(setup.ensure_checked()),
        "refresh" => Ok(setup.refresh()),
        "sign_in" => setup.sign_in_static(provider()?),
        "cancel" => {
            setup.cancel();
            Ok(setup.view())
        }
        "code" => {
            setup.send_code(text.unwrap_or_default())?;
            Ok(setup.view())
        }
        "open_sign_in_page" => {
            setup.open_sign_in_page()?;
            Ok(setup.view())
        }
        "install_plan" => Ok(setup.plan_view(provider()?)),
        "install" => setup.install(provider()?),
        "dismiss" => {
            setup.dismiss();
            Ok(setup.view())
        }
        _ => Err("Unknown AI link setup action.".into()),
    }
}

#[cfg(test)]
#[path = "ai_setup_tests.rs"]
mod tests;
