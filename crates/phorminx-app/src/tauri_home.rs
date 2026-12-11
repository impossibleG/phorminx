//! Tauri command boundary for Home: the counts and recent activity that no
//! other page already sends. The page passes its own local "start of the week"
//! and "start of yesterday", so days follow the user's clock and time zone.

use phorminx_persistence::Persistence;
use serde::Serialize;
use tauri::State;

use crate::tauri_investigations::InvestigationTauriState;

const FEED_LIMIT: usize = 30;

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeView {
    pub week: HomeWeekView,
    pub captures: Vec<HomeCaptureView>,
    pub incoming: Vec<HomeIncomingView>,
    pub meetings: Vec<HomeMeetingView>,
    /// Saved actions by how often they ran this week, most first.
    pub action_use: Vec<HomeActionUseView>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeWeekView {
    pub dictations: u64,
    pub meetings: u64,
    pub captures: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeCaptureView {
    pub investigation_id: i64,
    pub investigation_title: String,
    pub kind: String,
    pub label: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeIncomingView {
    pub contact_id: i64,
    pub contact_name: String,
    pub text: String,
    pub at_ms: i64,
    pub unread: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeMeetingView {
    pub id: i64,
    pub title: String,
    pub created_at_ms: i64,
    pub ended_at_ms: i64,
    pub has_final: bool,
    pub has_summary: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HomeActionUseView {
    pub action_id: String,
    pub runs: u64,
}

pub(crate) fn home_view(
    db: &Persistence,
    week_since_ms: i64,
    feed_since_ms: i64,
) -> Result<HomeView, String> {
    let home = db.home();
    let text = |error: phorminx_persistence::PersistenceError| error.to_string();
    let counts = home.counts_since(week_since_ms).map_err(text)?;
    Ok(HomeView {
        week: HomeWeekView {
            dictations: counts.dictations,
            meetings: counts.meetings,
            captures: counts.captures,
        },
        captures: home
            .recent_captures(feed_since_ms, FEED_LIMIT)
            .map_err(text)?
            .into_iter()
            .map(|c| HomeCaptureView {
                investigation_id: c.investigation_id,
                investigation_title: c.investigation_title,
                kind: c.kind,
                label: c.label,
                created_at_ms: c.created_at_ms,
            })
            .collect(),
        incoming: home
            .recent_incoming(feed_since_ms, FEED_LIMIT)
            .map_err(text)?
            .into_iter()
            .map(|m| HomeIncomingView {
                contact_id: m.contact_id,
                contact_name: m.contact_name,
                text: m.text,
                at_ms: m.at_ms,
                unread: m.unread,
            })
            .collect(),
        meetings: home
            .recent_meetings(feed_since_ms, FEED_LIMIT)
            .map_err(text)?
            .into_iter()
            .map(|m| HomeMeetingView {
                id: m.id,
                title: m.title,
                created_at_ms: m.created_at_ms,
                ended_at_ms: m.ended_at_ms,
                has_final: m.has_final,
                has_summary: m.has_summary,
            })
            .collect(),
        action_use: home
            .action_use_since(week_since_ms)
            .map_err(text)?
            .into_iter()
            .map(|u| HomeActionUseView {
                action_id: u.action_id,
                runs: u.runs,
            })
            .collect(),
    })
}

#[tauri::command]
pub(crate) fn host_home_snapshot(
    week_since_ms: i64,
    feed_since_ms: i64,
    state: State<'_, InvestigationTauriState>,
) -> Result<HomeView, String> {
    let service = state.service()?;
    let db = service.db()?;
    home_view(&db, week_since_ms, feed_since_ms)
}
