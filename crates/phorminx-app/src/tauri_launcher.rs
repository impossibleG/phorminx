//! Tauri boundary for the Launcher page: the user's groups and actions on
//! the free main-panel keys (ADR-021, "Launcher groups"). Every change is
//! checked here against the tree rules and the keys other entries use; the
//! page only shows what comes back.

use std::path::PathBuf;

use phorminx_persistence::Persistence;
use serde::Serialize;
use tauri::{AppHandle, Manager};

use crate::integrations::Service;
use crate::launcher_investigations::LauncherInvestigations;
use crate::launcher_messaging::LauncherMessaging;
use crate::launcher_tree::{
    self, ActionRef, Catalog, Edit, LauncherTree, MAX_DEPTH, Node, ROOT_KEYS, Store,
};
use crate::tauri_messaging::MessagingHost;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeView {
    digit: u8,
    path: Vec<u8>,
    kind: &'static str,
    /// The group's name, or the action's label.
    name: String,
    /// Why an action does nothing now.
    reason: Option<String>,
    /// Where an action comes from ("Vault", "Action").
    source: Option<String>,
    target: Option<ActionRef>,
    children: Vec<NodeView>,
    /// Keys still free inside a group.
    free_digits: Vec<u8>,
    /// Levels of groups down to this one (1 on the main panel).
    level: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotView {
    digit: u8,
    /// What else uses this main-panel key now.
    used_by: Option<String>,
    node: Option<NodeView>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickAction {
    id: String,
    label: String,
    reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickApp {
    id: String,
    name: String,
    reason: Option<String>,
    actions: Vec<PickAction>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PickHttp {
    id: String,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unplaced {
    app_id: String,
    app_name: String,
    action_id: String,
    label: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherPage {
    /// The tree file could not be read; nothing can be edited.
    error: Option<String>,
    slots: Vec<SlotView>,
    apps: Vec<PickApp>,
    http_actions: Vec<PickHttp>,
    not_on_launcher: Vec<Unplaced>,
    max_depth: usize,
    /// How to undo the last removal, and what it was.
    undo: Option<Edit>,
    undo_label: Option<String>,
}

/// The profile folder, the saved HTTP actions and the main-panel keys other
/// entries use, computed exactly as the launcher does.
struct Context {
    store: Store,
    actions: Vec<phorminx_assistant::ActionConfig>,
    fixed: Vec<(u8, String)>,
}

fn context(app: &AppHandle) -> Result<Context, String> {
    let host = app.state::<MessagingHost>();
    let (database, profile) = host.profile_paths();
    let profile: PathBuf = profile
        .ok_or("The launcher settings are unavailable.")?
        .to_path_buf();
    let actions = phorminx_assistant::ConfigStore::new(profile.join("assistant.json"))
        .load()
        .map(|config| config.actions)
        .unwrap_or_default();
    let action_keys: Vec<u8> = actions.iter().filter_map(|a| a.launcher_slot).collect();
    let layout = Persistence::open(database)
        .ok()
        .map(|db| LauncherMessaging::load(&db))
        .unwrap_or_default()
        .layout(&action_keys);
    let taken: Vec<u8> = action_keys
        .iter()
        .copied()
        .chain(layout.main_rows().into_iter().map(|(key, _)| key))
        .collect();
    let investigations = LauncherInvestigations::launcher_key(&taken);
    Ok(Context {
        store: Store::new(&profile),
        fixed: launcher_tree::fixed_rows(&actions, &layout, investigations),
        actions,
    })
}

fn service() -> Result<std::sync::Arc<Service>, String> {
    Service::try_global().ok_or_else(|| "Integrations are unavailable.".to_owned())
}

fn source_of(target: &ActionRef, catalog: &Catalog) -> String {
    match target {
        ActionRef::Integration { app_id, .. } => catalog
            .apps
            .iter()
            .find(|a| &a.id == app_id)
            .map_or_else(|| app_id.clone(), |a| a.name.clone()),
        ActionRef::HttpAction { .. } => "Action".to_owned(),
    }
}

fn node_view(
    tree: &LauncherTree,
    catalog: &Catalog,
    fixed: &[(u8, String)],
    path: Vec<u8>,
    node: &Node,
) -> NodeView {
    let digit = *path.last().unwrap_or(&0);
    let level = tree.names(&path).len();
    match node {
        Node::Group { name, children } => NodeView {
            digit,
            kind: "group",
            name: name.clone(),
            reason: None,
            source: None,
            target: None,
            children: children
                .iter()
                .map(|(child, node)| {
                    let mut child_path = path.clone();
                    child_path.push(*child);
                    node_view(tree, catalog, fixed, child_path, node)
                })
                .collect(),
            free_digits: tree.free_digits(&path, fixed),
            level,
            path,
        },
        Node::Action { target, label } => {
            let resolved = catalog.resolve(target, label);
            NodeView {
                digit,
                kind: "action",
                name: resolved.label,
                reason: resolved.fire.err(),
                source: Some(source_of(target, catalog)),
                target: Some(target.clone()),
                children: Vec::new(),
                free_digits: Vec::new(),
                level,
                path,
            }
        }
    }
}

fn page(tree: Result<LauncherTree, String>, context: &Context) -> LauncherPage {
    let catalog = service()
        .map(|service| launcher_tree::catalog(&service, &context.actions))
        .unwrap_or_else(|_| Catalog {
            apps: Vec::new(),
            http_actions: context
                .actions
                .iter()
                .map(|a| (a.id.clone(), a.name.clone()))
                .collect(),
        });
    let (tree, error) = match tree {
        Ok(tree) => (tree, None),
        Err(error) => (LauncherTree::default(), Some(error)),
    };
    let slots = ROOT_KEYS
        .map(|digit| SlotView {
            digit,
            used_by: context
                .fixed
                .iter()
                .find(|(key, _)| *key == digit)
                .map(|(_, label)| label.clone()),
            node: tree
                .root
                .get(&digit)
                .map(|node| node_view(&tree, &catalog, &context.fixed, vec![digit], node)),
        })
        .collect();
    let refs = tree.refs();
    let mut not_on_launcher = Vec::new();
    let apps = catalog
        .apps
        .iter()
        .map(|app| PickApp {
            id: app.id.clone(),
            name: app.name.clone(),
            reason: app.unavailable.clone(),
            actions: app
                .actions
                .iter()
                .filter(|action| action.approved)
                .map(|action| {
                    let target = ActionRef::Integration {
                        app_id: app.id.clone(),
                        action_id: action.id.clone(),
                    };
                    if !refs.contains(&target) {
                        not_on_launcher.push(Unplaced {
                            app_id: app.id.clone(),
                            app_name: app.name.clone(),
                            action_id: action.id.clone(),
                            label: action.label.clone(),
                        });
                    }
                    PickAction {
                        id: action.id.clone(),
                        label: action.label.clone(),
                        reason: catalog.resolve(&target, &action.label).fire.err(),
                    }
                })
                .collect(),
        })
        .collect();
    LauncherPage {
        error,
        slots,
        apps,
        http_actions: catalog
            .http_actions
            .iter()
            .map(|(id, name)| PickHttp {
                id: id.clone(),
                name: name.clone(),
            })
            .collect(),
        not_on_launcher,
        max_depth: MAX_DEPTH,
        undo: None,
        undo_label: None,
    }
}

/// Gives newly approved apps their default place. Called when actions are
/// approved and whenever the page loads; it never moves what is there.
pub(crate) fn place_new_apps(app: &AppHandle) {
    if let (Ok(context), Ok(service)) = (context(app), service()) {
        let _ = launcher_tree::place_and_load(&context.store, &service, &context.fixed);
    }
}

/// After Remove in Integrations: pairing the app again may give it a place
/// again (if its entries are gone by then).
pub(crate) fn forget_app(app: &AppHandle, app_id: &str) {
    if let Ok(context) = context(app) {
        let _ = context.store.update(|tree| {
            tree.forget_app(app_id);
            Ok(())
        });
    }
}

/// Where an app's actions are on the launcher, for its Integrations card.
pub(crate) fn place_of(app: &AppHandle) -> impl Fn(&str) -> String {
    let tree = context(app).ok().and_then(|c| c.store.load().ok());
    move |app_id: &str| {
        let Some(tree) = &tree else {
            return String::new();
        };
        let paths = tree
            .paths_of(|r| matches!(r, ActionRef::Integration { app_id: id, .. } if id == app_id));
        match paths.first() {
            None => "Not on the launcher. Add its actions on the Launcher page.".to_owned(),
            Some(path) => {
                let parent = &path[..path.len() - 1];
                let names = tree.names(parent);
                let mut place = format!("On the launcher: key {}", path[0]);
                for name in names {
                    place.push_str(" \u{203a} ");
                    place.push_str(&name);
                }
                if paths.len() > 1 {
                    place.push_str(" and elsewhere");
                }
                place
            }
        }
    }
}

#[tauri::command(async)]
pub fn launcher_tree_get(app: AppHandle) -> Result<LauncherPage, String> {
    let context = context(&app)?;
    let tree = match service() {
        Ok(service) => launcher_tree::place_and_load(&context.store, &service, &context.fixed),
        Err(_) => context.store.load(),
    };
    Ok(page(tree, &context))
}

/// Applies one change. The tree rules (free keys, named groups, four levels)
/// are checked here; a refused change leaves the file as it was.
#[tauri::command(async)]
pub fn launcher_tree_edit(edit: Edit, app: AppHandle) -> Result<LauncherPage, String> {
    let context = context(&app)?;
    let removed_label = match &edit {
        Edit::Remove { path } => context.store.load()?.node(path).map(|node| match node {
            Node::Group { name, .. } => name.clone(),
            Node::Action { label, .. } if !label.is_empty() => label.clone(),
            Node::Action { .. } => "the action".to_owned(),
        }),
        _ => None,
    };
    let applied = context
        .store
        .update(|tree| tree.apply(edit, &context.fixed))?;
    let mut page = page(context.store.load(), &context);
    page.undo = applied.undo;
    page.undo_label = removed_label;
    Ok(page)
}
