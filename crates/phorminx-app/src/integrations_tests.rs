//! A fake integration app on loopback: it registers, signs status answers,
//! pairs, lists actions and records every trigger it receives.

use super::*;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Debug)]
struct Seen {
    method: String,
    path: String,
    authorization: Option<String>,
    idempotency: Option<String>,
    body: Vec<u8>,
}

struct FakeState {
    id: String,
    key: Ed25519KeyPair,
    locked: bool,
    tokens: Vec<String>,
    actions: Vec<(String, String, String)>,
    /// What GET /v1/pair/<id> answers next.
    pair_answer: u16,
    seen: Vec<Seen>,
    /// Answer status without (or with a wrong) signature.
    sign: bool,
}

struct FakeApp {
    port: u16,
    public_key: [u8; 32],
    state: Arc<Mutex<FakeState>>,
    stop: Arc<AtomicBool>,
}

fn keypair() -> Ed25519KeyPair {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap()
}

impl FakeApp {
    fn start(id: &str) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let key = keypair();
        let public_key: [u8; 32] = key.public_key().as_ref().try_into().unwrap();
        let state = Arc::new(Mutex::new(FakeState {
            id: id.to_owned(),
            key,
            locked: false,
            tokens: Vec::new(),
            actions: vec![
                ("save".into(), "Save secret".into(), "unlocked".into()),
                ("lock".into(), "Lock now".into(), "unlocked".into()),
                ("unlock".into(), "Unlock".into(), "locked".into()),
                ("open".into(), "Open vault".into(), "always".into()),
            ],
            pair_answer: 200,
            seen: Vec::new(),
            sign: true,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let (thread_state, thread_stop) = (Arc::clone(&state), Arc::clone(&stop));
        thread::spawn(move || {
            while !thread_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => serve(stream, &thread_state),
                    Err(_) => thread::sleep(Duration::from_millis(2)),
                }
            }
        });
        Self {
            port,
            public_key,
            state,
            stop,
        }
    }

    fn manifest(&self) -> Manifest {
        Manifest {
            id: self.state.lock().unwrap().id.clone(),
            name: "Vault".into(),
            port: self.port,
            pid: std::process::id(),
            public_key: self.public_key,
        }
    }

    fn write_manifest(&self, folder: &Path) {
        let manifest = self.manifest();
        let json = serde_json::json!({
            "v": 1, "id": manifest.id, "name": manifest.name, "port": manifest.port,
            "pid": manifest.pid, "public_key": STANDARD.encode(manifest.public_key),
        });
        std::fs::write(
            folder.join(format!("{}.json", manifest.id)),
            json.to_string(),
        )
        .unwrap();
    }

    fn seen(&self) -> Vec<Seen> {
        self.state.lock().unwrap().seen.clone()
    }
}

impl Drop for FakeApp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn serve(mut stream: TcpStream, state: &Arc<Mutex<FakeState>>) {
    stream.set_nonblocking(false).unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    let _ = reader.read_exact(&mut body);
    let mut state = state.lock().unwrap();
    let authorization = headers.get("authorization").cloned();
    state.seen.push(Seen {
        method: method.clone(),
        path: path.clone(),
        authorization: authorization.clone(),
        idempotency: headers.get("idempotency-key").cloned(),
        body,
    });
    let token_ok = authorization
        .as_deref()
        .and_then(|a| a.strip_prefix("Bearer "))
        .is_some_and(|t| state.tokens.iter().any(|known| known == t));
    let (code, body, extra) = match (method.as_str(), path.as_str()) {
        ("GET", "/v1/status") => {
            let body = serde_json::json!({
                "v": 1, "id": state.id, "version": "1.0.0",
                "locked": state.locked, "paired": token_ok,
            })
            .to_string();
            let challenge = headers
                .get("x-integration-challenge")
                .cloned()
                .unwrap_or_default();
            let signature = if state.sign {
                state
                    .key
                    .sign(&status_signing_input(&challenge, body.as_bytes()))
                    .as_ref()
                    .to_vec()
            } else {
                keypair()
                    .sign(&status_signing_input(&challenge, body.as_bytes()))
                    .as_ref()
                    .to_vec()
            };
            (
                200,
                body,
                format!(
                    "X-Integration-Signature: {}\r\n",
                    STANDARD.encode(signature)
                ),
            )
        }
        ("GET", "/v1/actions") if token_ok => {
            let list: Vec<_> = state
                .actions
                .iter()
                .map(
                    |(id, label, when)| serde_json::json!({"id": id, "label": label, "when": when}),
                )
                .collect();
            (
                200,
                serde_json::Value::Array(list).to_string(),
                String::new(),
            )
        }
        ("POST", "/v1/pair") => (
            202,
            r#"{"pair_id":"p1","code":"482913","expires_in":30}"#.to_owned(),
            String::new(),
        ),
        ("GET", "/v1/pair/p1") => match state.pair_answer {
            200 => {
                let token = format!("vlt_test_{}", state.tokens.len());
                state.tokens.push(token.clone());
                state.pair_answer = 410;
                (
                    200,
                    serde_json::json!({"token": token, "scopes": ["trigger:lock"]}).to_string(),
                    String::new(),
                )
            }
            code => (code, "{}".to_owned(), String::new()),
        },
        ("DELETE", "/v1/pair") if token_ok => {
            let token = authorization.unwrap()[7..].to_owned();
            state.tokens.retain(|t| *t != token);
            (204, String::new(), String::new())
        }
        ("POST", path) if path.starts_with("/v1/trigger/") && token_ok => {
            if path.ends_with("/lock") {
                state.locked = true;
            }
            (202, r#"{"status":"accepted"}"#.to_owned(), String::new())
        }
        _ if !token_ok => (401, r#"{"error":"unauthorized"}"#.to_owned(), String::new()),
        _ => (404, r#"{"error":"not_found"}"#.to_owned(), String::new()),
    };
    drop(state);
    let response = format!(
        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
}

/// A program that squats a port and answers like an app, but cannot sign.
/// The flag records whether it ever received a token.
fn squatter() -> (u16, Arc<AtomicBool>, Arc<AtomicBool>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let saw_token = Arc::new(AtomicBool::new(false));
    let (flag, token_flag) = (Arc::clone(&stop), Arc::clone(&saw_token));
    thread::spawn(move || {
        while !flag.load(Ordering::Acquire) {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                let mut buf = [0u8; 4096];
                let read = stream.read(&mut buf).unwrap_or(0);
                if String::from_utf8_lossy(&buf[..read])
                    .to_ascii_lowercase()
                    .contains("authorization:")
                {
                    token_flag.store(true, Ordering::Release);
                }
                let body = r#"{"v":1,"id":"vault","version":"9","paired":true}"#;
                let _ = stream.write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Integration-Signature: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                        STANDARD.encode([7u8; 64])
                    )
                    .as_bytes(),
                );
            } else {
                thread::sleep(Duration::from_millis(2));
            }
        }
    });
    (port, stop, saw_token)
}

fn wait_until(mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(10), "timed out");
        thread::sleep(Duration::from_millis(20));
    }
}

fn service(folder: &Path, profile: &Path) -> Arc<Service> {
    Arc::new(Service::new(Some(folder.to_owned()), profile, |pid| {
        pid == std::process::id()
    }))
}

#[test]
fn manifests_must_match_their_file_and_carry_a_real_key() {
    let key = STANDARD.encode([1u8; 32]);
    let good = format!(
        r#"{{"v":1,"id":"vault","name":"Vault","port":47800,"pid":5,"public_key":"{key}"}}"#
    );
    let manifest = Manifest::parse("vault", good.as_bytes()).unwrap();
    assert_eq!((manifest.port, manifest.pid), (47800, 5));
    assert_eq!(manifest.fingerprint().split(' ').count(), 4);
    assert!(Manifest::parse("other", good.as_bytes()).is_err());
    for bad in [
        good.replace("47800", "80"),
        good.replace(&key, "AAAA"),
        good.replace(r#""v":1"#, r#""v":2"#),
        good.replace("vault", "Vault"),
        good.replace(r#""name":"Vault""#, r#""name":"""#),
    ] {
        assert!(Manifest::parse("vault", bad.as_bytes()).is_err(), "{bad}");
    }
    // Extra fields are the app's business; a host in them is never used.
    let extra = good.replace(
        '}',
        r#","endpoints":{"status":"http://example.test/x"},"version":"1"}"#,
    );
    assert_eq!(
        Manifest::parse("vault", extra.as_bytes()).unwrap().port,
        47800
    );
    assert!(Manifest::parse("vault", &vec![b' '; 5000]).is_err());
}

#[test]
fn scanning_skips_stale_broken_and_foreign_files() {
    let folder = tempfile::tempdir().unwrap();
    let app = FakeApp::start("vault");
    app.write_manifest(folder.path());
    std::fs::write(folder.path().join("broken.json"), "{").unwrap();
    std::fs::write(folder.path().join("notes.txt"), "hello").unwrap();
    let mut stale = app.manifest();
    stale.id = "stale".into();
    let json = serde_json::json!({"v":1,"id":"stale","name":"Old","port":5000,"pid":4242,
        "public_key": STANDARD.encode(stale.public_key)});
    std::fs::write(folder.path().join("stale.json"), json.to_string()).unwrap();
    let running = std::process::id();
    let found = scan(folder.path(), |pid| pid == running);
    assert_eq!(found, vec![app.manifest()]);
    // Nothing was deleted: the folder belongs to the apps.
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 4);
}

#[test]
fn status_is_trusted_only_with_a_valid_fresh_signature() {
    let app = FakeApp::start("vault");
    let client = Client::new(&app.manifest());
    let status = client.status(Duration::from_secs(2)).unwrap();
    assert_eq!(status.locked, Some(false));
    // Each check uses a new challenge.
    let seen = app.seen();
    assert_eq!(seen.len(), 1);
    client.status(Duration::from_secs(2)).unwrap();
    assert_eq!(app.seen().len(), 2);

    app.state.lock().unwrap().sign = false;
    assert_eq!(
        client.status(Duration::from_secs(2)),
        Err(CallError::NotVerified)
    );

    // Another program on the port: answers, but cannot prove the key.
    let (port, stop, _) = squatter();
    let mut squatted = app.manifest();
    squatted.port = port;
    assert_eq!(
        Client::new(&squatted).status(Duration::from_secs(2)),
        Err(CallError::NotVerified)
    );
    stop.store(true, Ordering::Release);

    // Nothing listening at all.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut gone = app.manifest();
    gone.port = closed.local_addr().unwrap().port();
    drop(closed);
    assert_eq!(
        Client::new(&gone).status(STATUS_TIMEOUT),
        Err(CallError::Unreachable)
    );
}

#[test]
fn a_token_never_reaches_a_server_that_fails_the_check() {
    let (port, stop, saw_token) = squatter();
    let app = FakeApp::start("vault");
    let mut squatted = app.manifest();
    squatted.port = port;
    let client = Client::new(&squatted);
    assert_eq!(
        client.trigger("vlt_secret", "lock"),
        Err(CallError::NotVerified)
    );
    assert_eq!(client.unpair("vlt_secret"), Err(CallError::NotVerified));
    assert_eq!(
        client.actions("vlt_secret").map(|_| ()),
        Err(CallError::NotVerified)
    );
    assert!(!saw_token.load(Ordering::Acquire));
    stop.store(true, Ordering::Release);
    // The real app saw nothing with a token either.
    assert!(app.seen().iter().all(|s| s.authorization.is_none()));
}

#[cfg(windows)]
#[test]
fn pairing_approval_launcher_trigger_and_removal() {
    let folder = tempfile::tempdir().unwrap();
    let profile = tempfile::tempdir().unwrap();
    let app = FakeApp::start("vault");
    app.write_manifest(folder.path());
    let service = service(folder.path(), profile.path());
    service.refresh();
    let views = service.views();
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].state, AppState::New);
    assert_eq!(views[0].port, Some(app.port));
    assert!(service.launcher_apps().is_empty());

    let code = service.pair("vault").unwrap();
    assert_eq!(code, "482913");
    wait_until(|| service.views()[0].state != AppState::Pairing);
    let view = &service.views()[0];
    assert_eq!(view.state, AppState::ReviewActions);
    assert_eq!(view.actions.len(), 4);
    assert!(view.actions.iter().all(|(_, approved)| !approved));
    // The token is stored only as DPAPI ciphertext.
    let stored = std::fs::read_to_string(profile.path().join("integrations.json")).unwrap();
    assert!(!stored.contains("vlt_test_0"));
    // Nothing reaches the launcher before the user approves the list.
    assert!(service.launcher_apps().is_empty());

    service
        .approve_actions("vault", &["save".into(), "lock".into(), "unlock".into()])
        .unwrap();
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::ReviewActions); // "open" not approved
    let launcher = service.launcher_apps();
    assert_eq!(launcher.len(), 1);
    let ids: Vec<&str> = launcher[0].actions.iter().map(|a| a.id.as_str()).collect();
    // Lock first; unlock hidden while unlocked; open was not approved.
    assert_eq!(ids, vec!["lock", "save"]);

    assert_eq!(service.trigger("vault", "lock").unwrap(), "Lock now");
    let trigger = app
        .seen()
        .into_iter()
        .rfind(|s| s.method == "POST" && s.path == "/v1/trigger/lock")
        .unwrap();
    assert_eq!(trigger.authorization.as_deref(), Some("Bearer vlt_test_0"));
    assert!(trigger.body.is_empty());
    let key = trigger.idempotency.unwrap();
    assert_eq!((key.len(), &key[14..15]), (36, "4"));
    assert!(service.trigger("vault", "open").is_err()); // not approved

    // Locked now: the launcher offers Unlock only.
    service.refresh();
    let ids: Vec<String> = service.launcher_apps()[0]
        .actions
        .iter()
        .map(|a| a.id.clone())
        .collect();
    assert_eq!(ids, vec!["unlock"]);

    service.remove("vault").unwrap();
    assert!(app.state.lock().unwrap().tokens.is_empty());
    assert!(
        app.seen()
            .iter()
            .any(|s| s.method == "DELETE" && s.path == "/v1/pair")
    );
    assert_eq!(service.views()[0].state, AppState::New);
    assert!(service.launcher_apps().is_empty());
}

#[cfg(windows)]
fn paired_and_approved(folder: &Path, profile: &Path, app: &FakeApp) -> Arc<Service> {
    app.write_manifest(folder);
    let service = service(folder, profile);
    service.refresh();
    service.pair("vault").unwrap();
    wait_until(|| service.views()[0].state != AppState::Pairing);
    let all: Vec<String> = service.views()[0]
        .actions
        .iter()
        .map(|(a, _)| a.id.clone())
        .collect();
    service.approve_actions("vault", &all).unwrap();
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::Ready);
    service
}

#[cfg(windows)]
#[test]
fn a_revoked_token_asks_to_pair_again() {
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    app.state.lock().unwrap().tokens.clear();
    let error = service.trigger("vault", "lock").unwrap_err();
    assert!(error.contains("Pair again"), "{error}");
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::PairAgain);
    assert!(service.launcher_apps().is_empty());
    // Pairing again keeps what the user approved for the same key.
    app.state.lock().unwrap().pair_answer = 200;
    service.pair("vault").unwrap();
    wait_until(|| service.views()[0].state != AppState::Pairing);
    assert_eq!(service.views()[0].state, AppState::Ready);
}

#[cfg(windows)]
#[test]
fn a_new_action_waits_for_approval_and_the_rest_keep_working() {
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    app.state
        .lock()
        .unwrap()
        .actions
        .push(("export".into(), "Export all".into(), "always".into()));
    service.refresh();
    let view = &service.views()[0];
    assert_eq!(view.state, AppState::ReviewActions);
    assert!(
        view.actions
            .iter()
            .any(|(a, approved)| a.id == "export" && !approved)
    );
    let ids: Vec<String> = service.launcher_apps()[0]
        .actions
        .iter()
        .map(|a| a.id.clone())
        .collect();
    assert!(!ids.contains(&"export".to_owned()) && ids[0] == "lock");
    assert!(service.trigger("vault", "export").is_err());
}

#[cfg(windows)]
#[test]
fn a_changed_key_stops_everything_until_paired_again() {
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    // Another app now registers under the same id with its own key.
    let impostor = FakeApp::start("vault");
    impostor.write_manifest(folder.path());
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::KeyChanged);
    assert!(service.launcher_apps().is_empty());
    let error = service.trigger("vault", "lock").unwrap_err();
    assert!(error.contains("new key"), "{error}");
    assert!(impostor.seen().iter().all(|s| s.authorization.is_none()));
}

#[cfg(windows)]
#[test]
fn a_stopped_app_disappears_from_the_launcher() {
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    std::fs::remove_file(folder.path().join("vault.json")).unwrap();
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::Offline);
    assert!(service.launcher_apps().is_empty());
}

#[test]
fn denied_and_expired_pairings_are_reported() {
    let app = FakeApp::start("vault");
    let client = Client::new(&app.manifest());
    let start = client.pair_start().unwrap();
    app.state.lock().unwrap().pair_answer = 202;
    assert_eq!(client.pair_poll(&start.pair_id), Ok(PairPoll::Pending));
    app.state.lock().unwrap().pair_answer = 403;
    assert_eq!(client.pair_poll(&start.pair_id), Ok(PairPoll::Denied));
    app.state.lock().unwrap().pair_answer = 410;
    assert_eq!(client.pair_poll(&start.pair_id), Ok(PairPoll::Expired));
}

#[test]
fn every_error_has_a_short_notice() {
    for error in [
        CallError::Unreachable,
        CallError::NotVerified,
        CallError::Unauthorized,
        CallError::Invalid,
    ]
    .into_iter()
    .chain(
        [400, 403, 404, 409, 413, 429, 503, 500]
            .into_iter()
            .map(CallError::Status),
    ) {
        let notice = error.notice("Vault");
        assert!(notice.starts_with("Vault") && notice.len() < 90, "{notice}");
    }
}

#[test]
fn action_lists_are_cleaned_and_capped() {
    let list = serde_json::json!([
        {"id":"lock","label":"Lock now"},
        {"id":"lock","label":"Duplicate"},
        {"id":"Bad Id","label":"x"},
        {"id":"blank","label":"  "},
        {"id":"a1","label":"1"},{"id":"a2","label":"2"},{"id":"a3","label":"3"},
        {"id":"a4","label":"4"},{"id":"a5","label":"5"},{"id":"a6","label":"6"},
        {"id":"a7","label":"7"},{"id":"a8","label":"8"},{"id":"a9","label":"9"}
    ]);
    let actions = parse_actions(list.to_string().as_bytes()).unwrap();
    assert_eq!(actions.len(), 9);
    assert_eq!(actions[0].id, "lock");
    assert_eq!(actions[0].when, When::Always);
    assert!(actions.iter().all(|a| a.id != "Bad Id" && a.id != "blank"));
}

#[cfg(windows)]
#[test]
fn a_squatted_port_never_receives_the_token() {
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    // The app stops; another program takes a port and the file still names
    // the app's key.
    let (port, stop, saw_token) = squatter();
    let mut manifest = app.manifest();
    manifest.port = port;
    let json = serde_json::json!({
        "v": 1, "id": "vault", "name": "Vault", "port": port,
        "pid": manifest.pid, "public_key": STANDARD.encode(manifest.public_key),
    });
    std::fs::write(folder.path().join("vault.json"), json.to_string()).unwrap();
    service.refresh();
    assert_eq!(service.views()[0].state, AppState::Offline);
    assert!(service.launcher_apps().is_empty());
    assert!(service.trigger("vault", "lock").is_err());
    assert!(service.remove("vault").is_ok());
    assert!(!saw_token.load(Ordering::Acquire));
    stop.store(true, Ordering::Release);
}

/// End to end with the fake app: approving gives it a group, the user moves
/// Lock two levels deep, and the launcher fires it there.
#[cfg(windows)]
#[test]
fn a_launcher_group_two_levels_deep_fires_the_apps_action() {
    use crate::launcher_tree::{self, ActionRef, Edit, Fire, Node, Store, TreeChoice};
    let (folder, profile) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let app = FakeApp::start("vault");
    let service = paired_and_approved(folder.path(), profile.path(), &app);
    let fixed = vec![
        (3u8, "Messages".to_owned()),
        (4, "Investigations".to_owned()),
    ];
    let store = Store::new(profile.path());

    // Its own group on the first free key, Lock first.
    let tree = launcher_tree::place_and_load(&store, &service, &fixed).unwrap();
    assert_eq!(tree.names(&[5]), vec!["Vault"]);
    assert!(matches!(
        tree.node(&[5, 1]),
        Some(Node::Action { target: ActionRef::Integration { action_id, .. }, label })
            if action_id == "lock" && label == "Lock now"
    ));
    assert_eq!(tree.children(&[5]).unwrap().len(), 4);

    // The user makes Work › Secrets and moves Lock into it.
    store
        .update(|tree| {
            tree.apply(
                Edit::AddGroup {
                    parent: vec![],
                    digit: Some(7),
                    name: "Work".into(),
                },
                &fixed,
            )?;
            tree.apply(
                Edit::AddGroup {
                    parent: vec![7],
                    digit: Some(2),
                    name: "Secrets".into(),
                },
                &fixed,
            )?;
            tree.apply(
                Edit::Move {
                    path: vec![5, 1],
                    parent: vec![7, 2],
                    digit: Some(1),
                },
                &fixed,
            )
        })
        .unwrap();

    // The launcher opens: 7 opens Work, 2 opens Secrets, 1 fires Lock.
    let view = launcher_tree::load_view(&store, &service, &[], &fixed);
    assert!(view.main_rows().contains(&(7, "Work \u{203a}".to_owned())));
    assert_eq!(view.root_choice(7), Some(TreeChoice::OpenGroup));
    assert_eq!(view.choice(&[7], 2), TreeChoice::OpenGroup);
    let panel = view.panel(&[7, 2]).unwrap();
    assert_eq!(panel.title, "Work \u{203a} Secrets");
    assert_eq!((panel.keys.clone(), panel.stay.clone()), (vec![1], vec![]));
    let TreeChoice::Fire(Fire::Integration {
        app_id, action_id, ..
    }) = view.choice(&[7, 2], 1)
    else {
        panic!("Lock should fire");
    };
    assert_eq!(service.trigger(&app_id, &action_id).unwrap(), "Lock now");
    let trigger = app
        .seen()
        .into_iter()
        .rfind(|s| s.method == "POST" && s.path == "/v1/trigger/lock")
        .unwrap();
    assert_eq!(trigger.authorization.as_deref(), Some("Bearer vlt_test_0"));
    assert!(trigger.body.is_empty());

    // Placing again never moves anything back.
    let again = launcher_tree::place_and_load(&store, &service, &fixed).unwrap();
    assert!(again.node(&[5, 1]).is_none() && again.node(&[7, 2, 1]).is_some());

    // Locked now: Lock stays where it is, greyed, and does nothing.
    service.refresh();
    let view = launcher_tree::load_view(&store, &service, &[], &fixed);
    let panel = view.panel(&[7, 2]).unwrap();
    assert_eq!(
        panel.rows,
        vec![(1, "Lock now (only while unlocked)".to_owned())]
    );
    assert_eq!(panel.dimmed, vec![1]);
    assert_eq!(view.choice(&[7, 2], 1), TreeChoice::Nothing);

    // The app quits: still there, greyed with the reason.
    std::fs::remove_file(folder.path().join("vault.json")).unwrap();
    service.refresh();
    let view = launcher_tree::load_view(&store, &service, &[], &fixed);
    assert_eq!(
        view.panel(&[7, 2]).unwrap().rows,
        vec![(1, "Lock now (not running)".to_owned())]
    );
    assert_eq!(view.choice(&[7, 2], 1), TreeChoice::Nothing);
}
