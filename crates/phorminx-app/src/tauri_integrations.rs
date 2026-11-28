//! Tauri boundary for Integrations: the settings page (allow, pair, approve
//! actions, hide, remove) and the toasts that confirm launcher
//! triggers. Every command runs off the main thread because pairing and
//! checks talk to the app over loopback.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::integrations::{AppView, Service};
use crate::tauri_investigations::{InvestigationTauriState, show_toast};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActionView {
    id: String,
    label: String,
    when: String,
    approved: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct IntegrationView {
    id: String,
    name: String,
    state: String,
    port: Option<u16>,
    fingerprint: Option<String>,
    locked: Option<bool>,
    version: String,
    actions: Vec<ActionView>,
    pair_code: Option<String>,
    /// Where its actions are on the launcher, in plain words.
    launcher_place: String,
    enabled: bool,
    notice: String,
}

impl From<AppView> for IntegrationView {
    fn from(view: AppView) -> Self {
        Self {
            id: view.id,
            name: view.name,
            state: serde_json::to_value(&view.state)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
            port: view.port,
            fingerprint: view.fingerprint,
            locked: view.locked,
            version: view.version,
            actions: view
                .actions
                .into_iter()
                .map(|(action, approved)| ActionView {
                    id: action.id,
                    label: action.label,
                    when: serde_json::to_value(action.when)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_default(),
                    approved,
                })
                .collect(),
            pair_code: view.pair_code,
            launcher_place: String::new(),
            enabled: view.enabled,
            notice: view.notice,
        }
    }
}

fn service(_app: &AppHandle) -> Result<Arc<Service>, String> {
    // The shell creates the service for its profile before any page opens.
    Service::try_global().ok_or_else(|| "Integrations are unavailable.".to_owned())
}

fn views(service: &Service, app: &AppHandle) -> Vec<IntegrationView> {
    let place = crate::tauri_launcher::place_of(app);
    service
        .views()
        .into_iter()
        .map(|view| {
            let mut view = IntegrationView::from(view);
            view.launcher_place = place(&view.id);
            view
        })
        .collect()
}

/// The page's list. `check` re-reads the folder and asks every app first.
#[tauri::command(async)]
pub fn integrations_list(check: bool, app: AppHandle) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    if check {
        service.refresh();
    }
    Ok(views(&service, &app))
}

/// Starts pairing and returns the code the app shows in its own window.
#[tauri::command(async)]
pub fn integrations_pair(id: String, app: AppHandle) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    service.pair(&id)?;
    Ok(views(&service, &app))
}

#[tauri::command(async)]
pub fn integrations_cancel_pair(
    id: String,
    app: AppHandle,
) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    service.cancel_pairing(&id);
    Ok(views(&service, &app))
}

/// Approves exactly the actions the user left ticked.
#[tauri::command(async)]
pub fn integrations_approve(
    id: String,
    actions: Vec<String>,
    app: AppHandle,
) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    service.approve_actions(&id, &actions)?;
    service.refresh();
    // A newly approved app gets its own group on a free key.
    crate::tauri_launcher::place_new_apps(&app);
    Ok(views(&service, &app))
}

#[tauri::command(async)]
pub fn integrations_set_enabled(
    id: String,
    enabled: bool,
    app: AppHandle,
) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    service.set_enabled(&id, enabled)?;
    service.refresh();
    Ok(views(&service, &app))
}

/// Forgets the app here and asks it to revoke the token.
#[tauri::command(async)]
pub fn integrations_remove(id: String, app: AppHandle) -> Result<Vec<IntegrationView>, String> {
    let service = service(&app)?;
    service.remove(&id)?;
    service.refresh();
    crate::tauri_launcher::forget_app(&app, &id);
    Ok(views(&service, &app))
}

/// A launcher key chose an integration action: run it off the control loop
/// and confirm with a toast.
pub(crate) fn launcher_trigger(
    app: &AppHandle,
    app_id: String,
    app_name: String,
    action_id: String,
) {
    let handle = app.clone();
    let _ = thread::Builder::new()
        .name("phorminx-integration-trigger".into())
        .spawn(move || {
            let result = service(&handle).and_then(|service| service.trigger(&app_id, &action_id));
            let toast = handle.state::<InvestigationTauriState>();
            match result {
                Ok(label) => show_toast(
                    &handle,
                    &toast,
                    &app_name,
                    &format!("{label}: done."),
                    false,
                ),
                Err(error) => show_toast(&handle, &toast, &app_name, &error, true),
            }
        });
}

/// Announces each newly registered app once, so the user knows where to
/// allow it. Nothing is paired without the user.
pub(crate) fn spawn_arrival_notices(app: AppHandle) {
    let _ = thread::Builder::new()
        .name("phorminx-integration-arrivals".into())
        .spawn(move || {
            // Give the first background check time to finish.
            thread::sleep(Duration::from_secs(5));
            loop {
                if let Ok(service) = service(&app) {
                    for name in service.take_new_arrivals() {
                        let toast = app.state::<InvestigationTauriState>();
                        show_toast(
                            &app,
                            &toast,
                            &format!("{name} wants to join your launcher"),
                            "Open Integrations in Phorminx to allow it.",
                            false,
                        );
                    }
                }
                thread::sleep(Duration::from_secs(15));
            }
        });
}
