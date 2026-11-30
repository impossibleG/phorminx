use super::*;
use std::collections::{HashMap, VecDeque};

// ---------------------------------------------------------------- fakes

fn finished(success: bool, stdout: &str) -> RunOutcome {
    RunOutcome::Finished {
        success,
        stdout: stdout.into(),
        stderr: String::new(),
    }
}

/// The JSON `claude auth status` printed on the development PC, signed out.
const CLAUDE_SIGNED_OUT: &str = r#"{
  "loggedIn": false,
  "authMethod": "none",
  "apiProvider": "firstParty",
  "loginExpiresAt": null
}"#;
const CLAUDE_EXPIRED_TEXT: &str =
    "Login: Expired — log in again\nNot logged in. Run claude auth login to authenticate.";
const CLAUDE_SIGNED_IN: &str = r#"{"loggedIn": true, "authMethod": "claude.ai"}"#;

/// A fake status CLI: answers each status command from a table that a test
/// can change while the setup runs.
#[derive(Default)]
struct FakeStatus {
    answers: Mutex<HashMap<String, RunOutcome>>,
    calls: Mutex<Vec<Vec<String>>>,
}

impl FakeStatus {
    fn set(&self, args: &[&str], outcome: RunOutcome) {
        self.answers.lock().unwrap().insert(args.join(" "), outcome);
    }
}

impl Runner for FakeStatus {
    fn run(&self, request: &RunRequest, _cancel: &AtomicBool) -> RunOutcome {
        self.calls.lock().unwrap().push(request.args.clone());
        self.answers
            .lock()
            .unwrap()
            .get(&request.args.join(" "))
            .cloned()
            .unwrap_or(RunOutcome::FailedToStart("no answer".into()))
    }
}

/// What a fake flow process does.
#[derive(Clone, Default)]
struct Script {
    /// Output printed on the first poll.
    output: String,
    /// Exit after this many polls (`None`: never exit by itself).
    exit_after: Option<usize>,
    success: bool,
    /// Exit once this line arrives on stdin.
    exit_on_input: Option<String>,
}

#[derive(Default)]
struct Record {
    spawned: Vec<(PathBuf, Vec<String>)>,
    killed: usize,
    input: Vec<String>,
}

struct FakeChild {
    script: Script,
    polls: usize,
    printed: bool,
    exited: bool,
    record: Arc<Mutex<Record>>,
    on_exit: Option<Box<dyn FnOnce() + Send>>,
}

impl FlowChild for FakeChild {
    fn try_wait(&mut self) -> Option<bool> {
        self.polls += 1;
        if !self.exited
            && self
                .script
                .exit_after
                .is_some_and(|after| self.polls > after)
        {
            self.exited = true;
        }
        if self.exited {
            if let Some(on_exit) = self.on_exit.take() {
                on_exit();
            }
            return Some(self.script.success);
        }
        None
    }

    fn kill(&mut self) {
        self.record.lock().unwrap().killed += 1;
        self.exited = true;
    }

    fn write_line(&mut self, text: &str) -> Result<(), String> {
        self.record.lock().unwrap().input.push(text.to_owned());
        if self.script.exit_on_input.as_deref() == Some(text) {
            self.exited = true;
        }
        Ok(())
    }

    fn take_output(&mut self) -> String {
        if self.printed {
            return String::new();
        }
        self.printed = true;
        self.script.output.clone()
    }
}

/// Starts fake processes from a queue of scripts. `on_exit` runs when a
/// process exits by itself, so a test can change what the status says.
#[derive(Default)]
struct FakeSpawner {
    scripts: Mutex<VecDeque<Script>>,
    record: Arc<Mutex<Record>>,
    on_exit: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Spawner for FakeSpawner {
    fn spawn(&self, program: &Path, args: &[String]) -> Result<Box<dyn FlowChild>, String> {
        self.record
            .lock()
            .unwrap()
            .spawned
            .push((program.to_path_buf(), args.to_vec()));
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .ok_or("no script")?;
        Ok(Box::new(FakeChild {
            script,
            polls: 0,
            printed: false,
            exited: false,
            record: Arc::clone(&self.record),
            on_exit: self.on_exit.lock().unwrap().take(),
        }))
    }
}

struct Fixture {
    setup: Arc<AiSetup>,
    status: Arc<FakeStatus>,
    spawner: Arc<FakeSpawner>,
    installed: Arc<Mutex<[bool; 2]>>,
}

fn fixture(installed: [bool; 2], tools: InstallTools) -> Fixture {
    let status = Arc::new(FakeStatus::default());
    let spawner = Arc::new(FakeSpawner::default());
    let installed = Arc::new(Mutex::new(installed));
    let present = Arc::clone(&installed);
    let setup = AiSetup::new(
        status.clone(),
        spawner.clone(),
        Arc::new(move |provider| {
            present.lock().unwrap()[slot(provider)]
                .then(|| PathBuf::from(format!("C:\\fake\\{}.exe", provider.key())))
        }),
        Arc::new(move || tools.clone()),
    )
    .with_timing(
        Duration::from_millis(300),
        Duration::from_millis(300),
        Duration::from_millis(5),
    );
    Fixture {
        setup: Arc::new(setup),
        status,
        spawner,
        installed,
    }
}

/// Waits until the running task ended and returns its view.
fn wait_for_end(setup: &AiSetup) -> TaskView {
    let started = Instant::now();
    loop {
        let task = setup.view().task.expect("a task");
        if task.phase != "running" {
            return task;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "the task did not end"
        );
        thread::sleep(Duration::from_millis(5));
    }
}

// ---------------------------------------------------------------- status

#[test]
fn claude_status_json_is_read() {
    assert_eq!(
        parse_claude_status(false, CLAUDE_SIGNED_OUT),
        CliState::SignedOut
    );
    assert_eq!(parse_claude_status(true, CLAUDE_SIGNED_IN), CliState::Ready);
    // A warning line before the JSON does not matter.
    assert_eq!(
        parse_claude_status(true, &format!("note: update available\n{CLAUDE_SIGNED_IN}")),
        CliState::Ready
    );
    assert_eq!(
        parse_claude_status(true, "something new"),
        CliState::Unknown
    );
    assert_eq!(
        parse_claude_status(
            false,
            "Not logged in. Run claude auth login to authenticate."
        ),
        CliState::SignedOut
    );
    assert!(claude_text_says_expired(CLAUDE_EXPIRED_TEXT));
    assert!(!claude_text_says_expired(
        "Not logged in. Run claude auth login to authenticate."
    ));
}

#[test]
fn codex_status_text_is_read() {
    assert_eq!(
        parse_codex_status(true, "Logged in using ChatGPT\n"),
        CliState::Ready
    );
    assert_eq!(
        parse_codex_status(false, "Not logged in\n"),
        CliState::SignedOut
    );
    assert_eq!(
        parse_codex_status(true, "Not logged in\n"),
        CliState::SignedOut
    );
    assert_eq!(parse_codex_status(true, "??"), CliState::Unknown);
}

#[test]
fn status_checks_tell_missing_signed_out_expired_and_ready_apart() {
    let status = FakeStatus::default();
    let claude = PathBuf::from("C:\\fake\\claude.exe");
    let codex = PathBuf::from("C:\\fake\\codex.exe");
    assert_eq!(
        check_status(AiProvider::Claude, None, &status),
        CliState::NotInstalled
    );

    status.set(
        &["auth", "status", "--json"],
        finished(false, CLAUDE_SIGNED_OUT),
    );
    status.set(
        &["auth", "status", "--text"],
        finished(false, "Not logged in."),
    );
    assert_eq!(
        check_status(AiProvider::Claude, Some(&claude), &status),
        CliState::SignedOut
    );

    status.set(
        &["auth", "status", "--text"],
        finished(false, CLAUDE_EXPIRED_TEXT),
    );
    assert_eq!(
        check_status(AiProvider::Claude, Some(&claude), &status),
        CliState::Expired
    );

    status.set(
        &["auth", "status", "--json"],
        finished(true, CLAUDE_SIGNED_IN),
    );
    assert_eq!(
        check_status(AiProvider::Claude, Some(&claude), &status),
        CliState::Ready
    );

    status.set(
        &["login", "status"],
        finished(true, "Logged in using ChatGPT"),
    );
    assert_eq!(
        check_status(AiProvider::Codex, Some(&codex), &status),
        CliState::Ready
    );
    status.set(&["login", "status"], RunOutcome::TimedOut);
    assert_eq!(
        check_status(AiProvider::Codex, Some(&codex), &status),
        CliState::Unknown
    );
    // The status commands never prompt and never take the prompt flags.
    for args in status.calls.lock().unwrap().iter() {
        assert!(args[0] == "auth" || args[0] == "login", "{args:?}");
    }
}

#[test]
fn auth_errors_are_recognised_and_other_errors_are_not() {
    for text in [
        "Failed to authenticate. API Error: 401 {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"OAuth token has expired.\"}}",
        "OAuth session expired. Please run /login",
        "Invalid API key · Please run /login",
        "Not logged in · Please run /login",
        "Error: Not logged in. Run `codex login` first.",
        "unexpected status 401 Unauthorized: token_expired",
        "Your access token could not be refreshed because your refresh token has expired.",
    ] {
        assert!(is_auth_error(text), "{text}");
    }
    for text in [
        "API Error: 529 overloaded",
        "rate limit reached, try again later",
        "error sending request: connection reset",
        "",
    ] {
        assert!(!is_auth_error(text), "{text}");
    }
    assert_eq!(
        sign_in_again_message(AiProvider::Claude),
        "Claude needs you to sign in again."
    );
}

// ---------------------------------------------------------------- output parsing

#[test]
fn sign_in_links_come_only_from_the_providers() {
    let claude = "Opening browser to sign in…\nIf the browser didn't open, visit: https://claude.com/cai/oauth/authorize?code=true&client_id=x\n";
    assert_eq!(
        sign_in_url(claude).as_deref(),
        Some("https://claude.com/cai/oauth/authorize?code=true&client_id=x")
    );
    let codex = "Starting local login server on http://localhost:1455.\nIf your browser did not open, navigate to this URL to authenticate:\n\nhttps://auth.openai.com/oauth/authorize?response_type=code&client_id=app";
    assert_eq!(
        sign_in_url(codex).as_deref(),
        Some("https://auth.openai.com/oauth/authorize?response_type=code&client_id=app")
    );
    assert_eq!(
        sign_in_url("visit https://claude.ai.evil.example/login"),
        None
    );
    assert_eq!(sign_in_url("visit http://claude.ai/login"), None);
    assert_eq!(sign_in_url("nothing here"), None);
}

#[test]
fn progress_keeps_the_last_readable_line() {
    let winget = "Found Claude Code [Anthropic.ClaudeCode] Version 2.1.332\r\nDownloading https://downloads.claude.ai/x\r\n  ██████        1.00 MB / 4.00 MB\r  ████████████  4.00 MB / 4.00 MB\r\n";
    assert_eq!(
        last_progress_line(winget).as_deref(),
        Some("████████████  4.00 MB / 4.00 MB")
    );
    assert_eq!(last_progress_line("\r\n  \r\n"), None);
}

// ---------------------------------------------------------------- install plans

#[test]
fn installs_use_winget_first_then_the_official_installer() {
    let winget = PathBuf::from("C:\\winget.exe");
    let powershell = PathBuf::from("C:\\powershell.exe");
    let both = InstallTools {
        winget: Some(winget.clone()),
        powershell: Some(powershell.clone()),
    };
    for (provider, id) in [
        (AiProvider::Claude, CLAUDE_WINGET_ID),
        (AiProvider::Codex, CODEX_WINGET_ID),
    ] {
        let plan = install_plan(provider, &both);
        let InstallMethod::Run { program, args } = &plan.method else {
            panic!("{plan:?}");
        };
        assert_eq!(program, &winget);
        assert_eq!(&args[..4], ["install", "--id", id, "--exact"]);
        for flag in ["--silent", "--disable-interactivity", "--source"] {
            assert!(args.iter().any(|arg| arg == flag), "{flag}");
        }
        assert!(plan.summary.contains(id), "{}", plan.summary);
    }

    let no_winget = InstallTools {
        winget: None,
        powershell: Some(powershell.clone()),
    };
    let plan = install_plan(AiProvider::Claude, &no_winget);
    assert_eq!(
        plan.method,
        InstallMethod::Run {
            program: powershell,
            args: vec![
                "-NoProfile".into(),
                "-NonInteractive".into(),
                "-ExecutionPolicy".into(),
                "Bypass".into(),
                "-Command".into(),
                "irm https://claude.ai/install.ps1 | iex".into(),
            ],
        }
    );
    assert!(plan.summary.contains(CLAUDE_INSTALL_SCRIPT));
    assert_eq!(
        install_plan(AiProvider::Codex, &no_winget).method,
        InstallMethod::OpenPage(CODEX_DOWNLOAD_PAGE.into())
    );
    assert!(matches!(
        install_plan(AiProvider::Claude, &InstallTools::default()).method,
        InstallMethod::OpenPage(_)
    ));
}

// ---------------------------------------------------------------- flows

#[test]
fn a_flow_ends_when_the_process_exits_and_is_not_killed() {
    let record = Arc::new(Mutex::new(Record::default()));
    let mut child = FakeChild {
        script: Script {
            output: "hello".into(),
            exit_after: Some(3),
            success: true,
            ..Default::default()
        },
        polls: 0,
        printed: false,
        exited: false,
        record: Arc::clone(&record),
        on_exit: None,
    };
    let (_tx, rx) = mpsc::channel();
    let mut seen = String::new();
    let end = drive_flow(
        &mut child,
        Duration::from_secs(5),
        Duration::from_millis(1),
        &AtomicBool::new(false),
        &rx,
        |text| seen.push_str(text),
    );
    assert_eq!(end, FlowEnd::Exited(true));
    assert_eq!(seen, "hello");
    assert_eq!(record.lock().unwrap().killed, 0);
}

#[test]
fn sign_in_succeeds_once_the_cli_reports_signed_in() {
    let f = fixture([true, true], InstallTools::default());
    f.status.set(
        &["auth", "status", "--json"],
        finished(false, CLAUDE_SIGNED_OUT),
    );
    f.status.set(
        &["auth", "status", "--text"],
        finished(false, CLAUDE_EXPIRED_TEXT),
    );
    f.status.set(
        &["login", "status"],
        finished(true, "Logged in using ChatGPT"),
    );
    f.setup.check_now();
    let view = f.setup.view();
    assert_eq!(view.providers[0].state, "expired");
    assert_eq!(view.providers[1].state, "ready");

    f.spawner.scripts.lock().unwrap().push_back(Script {
        output: "If the browser didn't open, visit: https://claude.com/cai/oauth/authorize?x=1\n"
            .into(),
        exit_after: Some(10),
        success: true,
        ..Default::default()
    });
    let status = Arc::clone(&f.status);
    *f.spawner.on_exit.lock().unwrap() = Some(Box::new(move || {
        status.set(
            &["auth", "status", "--json"],
            finished(true, CLAUDE_SIGNED_IN),
        );
    }));
    let started = f.setup.sign_in(AiProvider::Claude).unwrap();
    let task = started.task.unwrap();
    assert_eq!(
        (task.kind.as_str(), task.phase.as_str()),
        ("sign_in", "running")
    );
    assert_eq!(task.message, "Finish signing in in your browser…");
    assert!(task.accepts_code);
    // Only one sign-in at a time.
    assert!(f.setup.sign_in(AiProvider::Codex).is_err());

    let task = wait_for_end(&f.setup);
    assert_eq!(task.phase, "succeeded");
    assert_eq!(task.message, "Signed in to Claude.");
    assert_eq!(
        task.url.as_deref(),
        Some("https://claude.com/cai/oauth/authorize?x=1")
    );
    assert!(!task.accepts_code);
    assert_eq!(f.setup.status(AiProvider::Claude), Some(CliState::Ready));
    let record = f.spawner.record.lock().unwrap();
    assert_eq!(
        record.spawned,
        [(
            PathBuf::from("C:\\fake\\claude.exe"),
            vec!["auth".to_owned(), "login".into(), "--claudeai".into()]
        )]
    );
    assert_eq!(record.killed, 0);
    drop(record);
    f.setup.dismiss();
    assert!(f.setup.view().task.is_none());
}

#[test]
fn a_pasted_code_reaches_the_sign_in_process() {
    let f = fixture([true, true], InstallTools::default());
    f.status.set(
        &["auth", "status", "--json"],
        finished(true, CLAUDE_SIGNED_IN),
    );
    f.spawner.scripts.lock().unwrap().push_back(Script {
        exit_on_input: Some("abc#123".into()),
        success: true,
        ..Default::default()
    });
    f.setup.sign_in(AiProvider::Claude).unwrap();
    assert!(f.setup.send_code("two\nlines").is_err());
    f.setup.send_code("  abc#123 ").unwrap();
    assert_eq!(wait_for_end(&f.setup).phase, "succeeded");
    assert_eq!(f.spawner.record.lock().unwrap().input, ["abc#123"]);
    assert!(f.setup.send_code("late").is_err());
}

#[test]
fn cancelling_a_sign_in_stops_only_its_process() {
    let f = fixture([true, true], InstallTools::default());
    f.status
        .set(&["login", "status"], finished(false, "Not logged in"));
    f.spawner
        .scripts
        .lock()
        .unwrap()
        .push_back(Script::default());
    f.setup.sign_in(AiProvider::Codex).unwrap();
    assert!(!f.setup.view().task.unwrap().accepts_code);
    f.setup.cancel();
    let task = wait_for_end(&f.setup);
    assert_eq!(task.phase, "failed");
    assert_eq!(task.message, "Sign-in cancelled.");
    assert_eq!(f.spawner.record.lock().unwrap().killed, 1);
    assert_eq!(f.setup.status(AiProvider::Codex), Some(CliState::SignedOut));
    assert_eq!(
        f.spawner.record.lock().unwrap().spawned[0].1,
        ["login".to_owned()]
    );
}

#[test]
fn a_sign_in_that_never_finishes_times_out() {
    let f = fixture([true, true], InstallTools::default());
    f.status
        .set(&["login", "status"], finished(false, "Not logged in"));
    f.spawner
        .scripts
        .lock()
        .unwrap()
        .push_back(Script::default());
    f.setup.sign_in(AiProvider::Codex).unwrap();
    let task = wait_for_end(&f.setup);
    assert_eq!(task.phase, "failed");
    assert!(task.message.contains("did not finish"), "{}", task.message);
    assert_eq!(f.spawner.record.lock().unwrap().killed, 1);
}

#[test]
fn a_sign_in_that_exits_still_signed_out_fails_plainly() {
    let f = fixture([true, true], InstallTools::default());
    f.status
        .set(&["login", "status"], finished(false, "Not logged in"));
    f.spawner.scripts.lock().unwrap().push_back(Script {
        output: "Error logging in: port 1455 is in use\n".into(),
        exit_after: Some(1),
        success: false,
        ..Default::default()
    });
    f.setup.sign_in(AiProvider::Codex).unwrap();
    let task = wait_for_end(&f.setup);
    assert_eq!(task.phase, "failed");
    assert_eq!(
        task.message,
        "ChatGPT is still not signed in: Error logging in: port 1455 is in use"
    );
}

#[test]
fn sign_in_needs_the_cli_installed() {
    let f = fixture([false, false], InstallTools::default());
    assert_eq!(
        f.setup.sign_in(AiProvider::Claude).unwrap_err(),
        "Claude Code is not installed on this computer."
    );
}

#[test]
fn installing_runs_the_plan_then_detects_the_cli() {
    let f = fixture(
        [false, false],
        InstallTools {
            winget: Some(PathBuf::from("C:\\winget.exe")),
            powershell: None,
        },
    );
    f.status.set(
        &["auth", "status", "--json"],
        finished(false, CLAUDE_SIGNED_OUT),
    );
    f.status.set(
        &["auth", "status", "--text"],
        finished(false, "Not logged in."),
    );
    f.setup.check_now();
    assert_eq!(
        f.setup.status(AiProvider::Claude),
        Some(CliState::NotInstalled)
    );

    let plan = f.setup.plan_view(AiProvider::Claude).plan.unwrap();
    assert!(plan.installs);
    assert!(plan.summary.contains("Anthropic.ClaudeCode"));

    f.spawner.scripts.lock().unwrap().push_back(Script {
        output: "Found Claude Code [Anthropic.ClaudeCode]\r\nSuccessfully installed\r\n".into(),
        exit_after: Some(2),
        success: true,
        ..Default::default()
    });
    let installed = Arc::clone(&f.installed);
    *f.spawner.on_exit.lock().unwrap() = Some(Box::new(move || {
        installed.lock().unwrap()[0] = true;
    }));
    f.setup.install_arc(AiProvider::Claude).unwrap();
    let task = wait_for_end(&f.setup);
    assert_eq!(
        (task.kind.as_str(), task.phase.as_str()),
        ("install", "succeeded")
    );
    assert_eq!(
        task.message,
        "Claude Code is installed. Sign in to Claude to use it."
    );
    assert_eq!(
        f.setup.status(AiProvider::Claude),
        Some(CliState::SignedOut)
    );
    let spawned = &f.spawner.record.lock().unwrap().spawned;
    assert_eq!(spawned[0].0, PathBuf::from("C:\\winget.exe"));
}

#[test]
fn a_failed_install_says_why() {
    let f = fixture(
        [false, false],
        InstallTools {
            winget: Some(PathBuf::from("C:\\winget.exe")),
            powershell: None,
        },
    );
    f.spawner.scripts.lock().unwrap().push_back(Script {
        output: "No package found matching input criteria.\r\n".into(),
        exit_after: Some(1),
        success: false,
        ..Default::default()
    });
    f.setup.install_arc(AiProvider::Codex).unwrap();
    let task = wait_for_end(&f.setup);
    assert_eq!(task.phase, "failed");
    assert_eq!(
        task.message,
        "Codex could not be installed: No package found matching input criteria."
    );
}

#[test]
fn an_auth_failure_marks_the_provider_for_sign_in() {
    let f = fixture([true, true], InstallTools::default());
    f.status.set(
        &["login", "status"],
        finished(true, "Logged in using ChatGPT"),
    );
    f.setup.check_now();
    assert_eq!(f.setup.status(AiProvider::Codex), Some(CliState::Ready));
    f.setup.mark_auth_failed(AiProvider::Codex);
    assert_eq!(f.setup.view().providers[1].state, "expired");
}

// ---------------------------------------------------------------- real processes

#[cfg(windows)]
fn system32(program: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into()))
        .join("System32")
        .join(program)
}

/// The real spawner: a typed line reaches the process and its output comes
/// back. `set /p` reads one line, like a CLI waiting for a pasted code.
#[cfg(windows)]
#[test]
fn process_spawner_passes_input_and_collects_output() {
    let mut child = ProcessSpawner
        .spawn(
            &system32("cmd.exe"),
            &[
                "/v:on".into(),
                "/c".into(),
                "set /p CODE=& echo got !CODE!".into(),
            ],
        )
        .unwrap();
    let (tx, rx) = mpsc::channel::<String>();
    tx.send("pasted-code-123".into()).unwrap();
    let mut seen = String::new();
    let end = drive_flow(
        child.as_mut(),
        Duration::from_secs(20),
        Duration::from_millis(20),
        &AtomicBool::new(false),
        &rx,
        |text| seen.push_str(text),
    );
    assert_eq!(end, FlowEnd::Exited(true));
    assert!(seen.contains("got pasted-code-123"), "{seen:?}");
}

/// The real spawner stops a process on cancel, quickly.
#[cfg(windows)]
#[test]
fn process_spawner_cancel_stops_the_process() {
    let mut child = ProcessSpawner
        .spawn(
            &system32("PING.EXE"),
            &["-n".into(), "30".into(), "127.0.0.1".into()],
        )
        .unwrap();
    // Cancelled before the first poll: the process is stopped at once.
    let cancel = AtomicBool::new(true);
    let (_tx, rx) = mpsc::channel::<String>();
    let started = Instant::now();
    let end = drive_flow(
        child.as_mut(),
        Duration::from_secs(20),
        Duration::from_millis(20),
        &cancel,
        &rx,
        |_| {},
    );
    assert_eq!(end, FlowEnd::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// The real status commands of the CLIs installed on this computer. Run by
/// hand: `cargo test -p phorminx-app --lib real_status -- --ignored --nocapture`.
#[test]
#[ignore = "reads the real claude and codex CLIs"]
fn real_status_of_the_installed_clis() {
    let dirs = SearchDirs::from_env();
    for provider in AiProvider::ALL {
        let program = crate::ai_link::find_cli(provider, &dirs);
        let state = check_status(provider, program.as_deref(), &ProcessRunner);
        println!("{}: {:?} ({:?})", provider.label(), state, program);
    }
}
