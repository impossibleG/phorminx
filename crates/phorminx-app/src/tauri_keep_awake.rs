//! Tauri command boundary for Keep awake: one switch that holds a Windows
//! keep-awake request while it is on. Power settings are never changed; the
//! request ends when the switch goes off, its chosen time runs out, or
//! Phorminx closes.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use phorminx_windows::KeepAwake;
use serde::Serialize;
use tauri::State;

#[derive(Default)]
pub struct KeepAwakeState {
    session: Arc<Mutex<Option<KeepAwakeSession>>>,
    generation: AtomicU64,
}

/// The longest timed session Home and the Keep awake page can ask for.
const MAX_MINUTES: u32 = 24 * 60;

struct KeepAwakeSession {
    // Held only for its Drop, which hands the request back to Windows.
    _request: KeepAwake,
    started: Instant,
    started_at_ms: i64,
    keep_screen_on: bool,
    /// When a timed session ends by itself; `None` stays on until turned off.
    ends: Option<(Instant, i64)>,
    generation: u64,
}

impl KeepAwakeSession {
    fn expired(&self, now: Instant) -> bool {
        self.ends.is_some_and(|(ends, _)| now >= ends)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeepAwakeView {
    active: bool,
    keep_screen_on: bool,
    started_at_ms: Option<i64>,
    elapsed_ms: u64,
    /// When a timed session turns itself off.
    ends_at_ms: Option<i64>,
    /// How long the session lasted, when this call turned it off.
    ended_after_ms: Option<u64>,
}

impl KeepAwakeView {
    fn of(session: Option<&KeepAwakeSession>, ended_after_ms: Option<u64>) -> Self {
        Self {
            active: session.is_some(),
            keep_screen_on: session.is_some_and(|session| session.keep_screen_on),
            started_at_ms: session.map(|session| session.started_at_ms),
            elapsed_ms: session.map_or(0, |session| millis(session.started.elapsed().as_millis())),
            ends_at_ms: session.and_then(|session| session.ends.map(|(_, at_ms)| at_ms)),
            ended_after_ms,
        }
    }
}

#[tauri::command]
pub fn keep_awake_snapshot(state: State<'_, KeepAwakeState>) -> Result<KeepAwakeView, String> {
    let mut session = state.session.lock().map_err(|_| "Keep awake is unavailable.".to_owned())?;
    if session
        .as_ref()
        .is_some_and(|current| current.expired(Instant::now()))
    {
        *session = None;
    }
    Ok(KeepAwakeView::of(session.as_ref(), None))
}

/// Turns Keep awake on or off. Changing the screen choice while it is on
/// renews the request but keeps the running time. `minutes` turns it on for
/// that long (Home's "Turn on for 1 h"); without it, an already timed session
/// keeps its end and a new one stays on until turned off.
#[tauri::command]
pub fn keep_awake_set(
    active: bool,
    keep_screen_on: bool,
    minutes: Option<u32>,
    state: State<'_, KeepAwakeState>,
) -> Result<KeepAwakeView, String> {
    let mut session = state.session.lock().map_err(|_| "Keep awake is unavailable.".to_owned())?;
    let now = Instant::now();
    if session.as_ref().is_some_and(|current| current.expired(now)) {
        *session = None;
    }
    if !active {
        let ended = session.take().map(|ended| millis(ended.started.elapsed().as_millis()));
        return Ok(KeepAwakeView::of(None, ended));
    }
    let ends = match minutes {
        Some(minutes) => {
            let span = Duration::from_secs(u64::from(minutes.clamp(1, MAX_MINUTES)) * 60);
            Some((now + span, now_ms().saturating_add(span.as_millis() as i64)))
        }
        None => session.as_ref().and_then(|current| current.ends),
    };
    let generation = state.generation.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(current) = session
        .as_mut()
        .filter(|current| current.keep_screen_on == keep_screen_on)
    {
        current.ends = ends;
        current.generation = generation;
    } else {
        let (started, started_at_ms) = session.as_ref().map_or_else(
            || (now, now_ms()),
            |current| (current.started, current.started_at_ms),
        );
        // Release the old request first so only one is ever held.
        *session = None;
        let request = KeepAwake::start(keep_screen_on).map_err(|error| error.to_string())?;
        *session = Some(KeepAwakeSession {
            _request: request,
            started,
            started_at_ms,
            keep_screen_on,
            ends,
            generation,
        });
    }
    if let Some((ends, _)) = ends {
        end_when_due(Arc::clone(&state.session), generation, ends);
    }
    Ok(KeepAwakeView::of(session.as_ref(), None))
}

/// Ends a timed session when its time is up, unless it was changed since.
fn end_when_due(session: Arc<Mutex<Option<KeepAwakeSession>>>, generation: u64, ends: Instant) {
    let _ = std::thread::Builder::new()
        .name("phorminx-keep-awake-timer".into())
        .spawn(move || {
            std::thread::sleep(ends.saturating_duration_since(Instant::now()));
            if let Ok(mut session) = session.lock() {
                if session
                    .as_ref()
                    .is_some_and(|current| current.generation == generation)
                {
                    *session = None;
                }
            }
        });
}

fn millis(value: u128) -> u64 {
    value.min(u64::MAX as u128) as u64
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(i64::MAX as u128) as i64
}
