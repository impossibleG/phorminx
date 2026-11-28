//! The launcher tree (ADR-021, "Launcher groups"): what the user put on the
//! main-panel keys 3-9 that saved actions, Messages and Investigations leave
//! free. A key holds an action (an integration action or a saved HTTP action)
//! or a named group, whose panel lists its own entries on 1-9. Groups can hold
//! groups, up to four levels. Kept in the profile as `launcher-tree.json`.
//!
//! Entries whose app or action is gone stay in the tree: they show greyed with
//! a short reason and do nothing when pressed, and come back by themselves
//! when the app does. Only names and labels reach the overlay.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::integrations::When;

pub const TREE_FILE: &str = "launcher-tree.json";
pub const VERSION: u32 = 1;
/// Groups nest at most this deep (a group on the main panel is level 1).
pub const MAX_DEPTH: usize = 4;
pub const MAX_NAME: usize = 40;
/// The group new apps go into once the main panel has no room of their own.
pub const APPS_GROUP: &str = "Apps";
pub const ROOT_KEYS: RangeInclusive<u8> = 3..=9;
pub const CHILD_KEYS: RangeInclusive<u8> = 1..=9;

/// What an action entry fires.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ActionRef {
    /// An approved action of a paired integration app.
    Integration { app_id: String, action_id: String },
    /// A saved speak-and-send Action, started exactly like its own key.
    HttpAction { id: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Node {
    Action {
        target: ActionRef,
        /// The last label seen, shown while the app is away.
        #[serde(default)]
        label: String,
    },
    Group {
        name: String,
        #[serde(default, with = "digit_map")]
        children: BTreeMap<u8, Node>,
    },
}

impl Node {
    pub fn group(name: &str) -> Self {
        Node::Group {
            name: name.to_owned(),
            children: BTreeMap::new(),
        }
    }

    pub fn action(target: ActionRef, label: &str) -> Self {
        Node::Action {
            target,
            label: label.to_owned(),
        }
    }

    fn refs(&self, out: &mut Vec<ActionRef>) {
        match self {
            Node::Action { target, .. } => out.push(target.clone()),
            Node::Group { children, .. } => children.values().for_each(|c| c.refs(out)),
        }
    }

    /// Levels of groups in this node (0 for an action).
    fn group_levels(&self) -> usize {
        match self {
            Node::Action { .. } => 0,
            Node::Group { children, .. } => {
                1 + children.values().map(Node::group_levels).max().unwrap_or(0)
            }
        }
    }
}

/// Keys are written as JSON object keys ("5"). Serde's tagged enums buffer
/// their content, which turns integer keys into strings, so the digits are
/// converted here explicitly.
mod digit_map {
    use super::Node;
    use serde::de::Error;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(map: &BTreeMap<u8, Node>, out: S) -> Result<S::Ok, S::Error> {
        map.iter()
            .map(|(digit, node)| (digit.to_string(), node))
            .collect::<BTreeMap<String, &Node>>()
            .serialize(out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        input: D,
    ) -> Result<BTreeMap<u8, Node>, D::Error> {
        BTreeMap::<String, Node>::deserialize(input)?
            .into_iter()
            .map(|(key, node)| {
                key.parse::<u8>()
                    .map(|digit| (digit, node))
                    .map_err(|_| D::Error::custom(format!("{key:?} is not a launcher key")))
            })
            .collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherTree {
    pub v: u32,
    /// Main-panel key (3-9) to entry.
    #[serde(default, with = "digit_map")]
    pub root: BTreeMap<u8, Node>,
    /// Apps that already had their default place, so a group the user deleted
    /// stays deleted.
    #[serde(default)]
    pub placed_apps: Vec<String>,
}

impl Default for LauncherTree {
    fn default() -> Self {
        Self {
            v: VERSION,
            root: BTreeMap::new(),
            placed_apps: Vec::new(),
        }
    }
}

/// One change from the Launcher page. Paths are the keys pressed from the
/// main panel; an empty `parent` is the main panel itself. A missing `digit`
/// takes the first free key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Edit {
    AddGroup {
        parent: Vec<u8>,
        #[serde(default)]
        digit: Option<u8>,
        name: String,
    },
    AddAction {
        parent: Vec<u8>,
        #[serde(default)]
        digit: Option<u8>,
        target: ActionRef,
        #[serde(default)]
        label: String,
    },
    SetDigit {
        path: Vec<u8>,
        digit: u8,
    },
    Rename {
        path: Vec<u8>,
        name: String,
    },
    Move {
        path: Vec<u8>,
        parent: Vec<u8>,
        #[serde(default)]
        digit: Option<u8>,
    },
    Remove {
        path: Vec<u8>,
    },
    /// Puts a node back (the undo of Remove).
    Insert {
        parent: Vec<u8>,
        digit: u8,
        node: Node,
    },
}

/// What an edit did: where the entry is now, and how to undo a removal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Applied {
    pub path: Vec<u8>,
    pub undo: Option<Edit>,
}

/// Where a newly approved app was put.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Placement {
    Root(u8),
    /// (Apps group key, key inside it).
    InApps(u8, u8),
    NotPlaced,
}

/// An app whose approved actions may get a default group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewApp {
    pub id: String,
    pub name: String,
    /// The key it had before launcher groups (3-9), used when free.
    pub preferred_key: Option<u8>,
    /// Approved (id, label), Lock first.
    pub actions: Vec<(String, String)>,
}

fn clean_name(name: &str) -> Result<String, String> {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = name.trim();
    if name.is_empty() {
        return Err("Give the group a name.".into());
    }
    if name.chars().count() > MAX_NAME {
        return Err(format!("Keep the name under {} characters.", MAX_NAME + 1));
    }
    Ok(name.to_owned())
}

fn short_name(name: &str, fallback: &str) -> String {
    let name: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME)
        .collect();
    let name = name.trim();
    if name.is_empty() {
        fallback.to_owned()
    } else {
        name.to_owned()
    }
}

fn used_by(fixed: &[(u8, String)], digit: u8) -> Option<&str> {
    fixed
        .iter()
        .find(|(key, _)| *key == digit)
        .map(|(_, label)| label.as_str())
}

impl LauncherTree {
    /// The entry at `path`.
    pub fn node(&self, path: &[u8]) -> Option<&Node> {
        let (first, rest) = path.split_first()?;
        let mut node = self.root.get(first)?;
        for digit in rest {
            match node {
                Node::Group { children, .. } => node = children.get(digit)?,
                Node::Action { .. } => return None,
            }
        }
        Some(node)
    }

    /// The entries of the group at `path` (the main panel when empty).
    pub fn children(&self, path: &[u8]) -> Option<&BTreeMap<u8, Node>> {
        if path.is_empty() {
            return Some(&self.root);
        }
        match self.node(path)? {
            Node::Group { children, .. } => Some(children),
            Node::Action { .. } => None,
        }
    }

    fn children_mut(&mut self, path: &[u8]) -> Result<&mut BTreeMap<u8, Node>, String> {
        let missing = || "That group is no longer on the launcher.".to_owned();
        let mut map = &mut self.root;
        for digit in path {
            match map.get_mut(digit) {
                Some(Node::Group { children, .. }) => map = children,
                _ => return Err(missing()),
            }
        }
        Ok(map)
    }

    /// Every action entry in the tree.
    pub fn refs(&self) -> Vec<ActionRef> {
        let mut out = Vec::new();
        self.root.values().for_each(|node| node.refs(&mut out));
        out
    }

    /// Paths of the action entries that fire `target`.
    pub fn paths_of(&self, matches: impl Fn(&ActionRef) -> bool) -> Vec<Vec<u8>> {
        fn walk(
            map: &BTreeMap<u8, Node>,
            path: &mut Vec<u8>,
            matches: &dyn Fn(&ActionRef) -> bool,
            out: &mut Vec<Vec<u8>>,
        ) {
            for (digit, node) in map {
                path.push(*digit);
                match node {
                    Node::Action { target, .. } if matches(target) => out.push(path.clone()),
                    Node::Action { .. } => {}
                    Node::Group { children, .. } => walk(children, path, matches, out),
                }
                path.pop();
            }
        }
        let mut out = Vec::new();
        walk(&self.root, &mut Vec::new(), &matches, &mut out);
        out
    }

    /// Group names along `path`, for breadcrumbs.
    pub fn names(&self, path: &[u8]) -> Vec<String> {
        (1..=path.len())
            .filter_map(|end| match self.node(&path[..end])? {
                Node::Group { name, .. } => Some(name.clone()),
                Node::Action { .. } => None,
            })
            .collect()
    }

    /// Keys still free in the group at `parent` (the main panel when empty),
    /// leaving out keys other launcher entries use.
    pub fn free_digits(&self, parent: &[u8], fixed: &[(u8, String)]) -> Vec<u8> {
        let Some(map) = self.children(parent) else {
            return Vec::new();
        };
        let range = if parent.is_empty() {
            ROOT_KEYS
        } else {
            CHILD_KEYS
        };
        range
            .filter(|digit| !map.contains_key(digit))
            .filter(|digit| !parent.is_empty() || used_by(fixed, *digit).is_none())
            .collect()
    }

    /// Structure rules: keys in range (one entry per key by construction),
    /// named groups, at most `MAX_DEPTH` levels of groups.
    pub fn validate(&self) -> Result<(), String> {
        fn check(map: &BTreeMap<u8, Node>, level: usize) -> Result<(), String> {
            let range = if level == 1 { ROOT_KEYS } else { CHILD_KEYS };
            for (digit, node) in map {
                if !range.contains(digit) {
                    return Err(if level == 1 {
                        format!("Key {digit} can't be used on the main panel. Choose 3 to 9.")
                    } else {
                        format!("Key {digit} can't be used in a group. Choose 1 to 9.")
                    });
                }
                match node {
                    Node::Group { name, children } => {
                        clean_name(name)?;
                        if level > MAX_DEPTH {
                            return Err(format!("Groups can go at most {MAX_DEPTH} levels deep."));
                        }
                        check(children, level + 1)?;
                    }
                    Node::Action { target, .. } => match target {
                        ActionRef::Integration { app_id, action_id }
                            if app_id.is_empty() || action_id.is_empty() =>
                        {
                            return Err("That action is not complete.".into());
                        }
                        ActionRef::HttpAction { id } if id.is_empty() => {
                            return Err("That action is not complete.".into());
                        }
                        _ => {}
                    },
                }
            }
            Ok(())
        }
        if self.v != VERSION {
            return Err("This launcher file is from another Phorminx version.".into());
        }
        check(&self.root, 1)
    }

    /// Chooses the key for a new entry in `parent`: the wanted one when it is
    /// free, else (without a wish) the first free key.
    fn pick(
        &self,
        parent: &[u8],
        wanted: Option<u8>,
        fixed: &[(u8, String)],
    ) -> Result<u8, String> {
        let map = self
            .children(parent)
            .ok_or("That group is no longer on the launcher.")?;
        let root = parent.is_empty();
        match wanted {
            Some(digit) => {
                let range = if root { ROOT_KEYS } else { CHILD_KEYS };
                if !range.contains(&digit) {
                    return Err(if root {
                        "Choose a key from 3 to 9.".into()
                    } else {
                        "Choose a key from 1 to 9.".into()
                    });
                }
                if root && let Some(label) = used_by(fixed, digit) {
                    return Err(format!("Key {digit} is used by {label}."));
                }
                if map.contains_key(&digit) {
                    return Err(format!("Key {digit} is already used here."));
                }
                Ok(digit)
            }
            None => self
                .free_digits(parent, fixed)
                .first()
                .copied()
                .ok_or_else(|| {
                    if root {
                        "The main panel has no free key. Put this in a group.".to_owned()
                    } else {
                        "This group is full: it has an entry on every key.".to_owned()
                    }
                }),
        }
    }

    /// Applies one edit, or leaves the tree as it was and says why not.
    /// `fixed` are the main-panel keys other launcher entries use.
    pub fn apply(&mut self, edit: Edit, fixed: &[(u8, String)]) -> Result<Applied, String> {
        let mut next = self.clone();
        let applied = next.apply_unchecked(edit, fixed)?;
        next.validate()?;
        *self = next;
        Ok(applied)
    }

    fn apply_unchecked(&mut self, edit: Edit, fixed: &[(u8, String)]) -> Result<Applied, String> {
        let at = |parent: &[u8], digit: u8| {
            let mut path = parent.to_vec();
            path.push(digit);
            path
        };
        match edit {
            Edit::AddGroup {
                parent,
                digit,
                name,
            } => {
                let name = clean_name(&name)?;
                let digit = self.pick(&parent, digit, fixed)?;
                self.children_mut(&parent)?
                    .insert(digit, Node::group(&name));
                Ok(Applied {
                    path: at(&parent, digit),
                    undo: None,
                })
            }
            Edit::AddAction {
                parent,
                digit,
                target,
                label,
            } => {
                let digit = self.pick(&parent, digit, fixed)?;
                let label = short_name(&label, "");
                self.children_mut(&parent)?
                    .insert(digit, Node::action(target, &label));
                Ok(Applied {
                    path: at(&parent, digit),
                    undo: None,
                })
            }
            Edit::SetDigit { path, digit } => {
                let (old, parent) = path.split_last().ok_or("Choose an entry first.")?;
                if *old == digit {
                    return Ok(Applied { path, undo: None });
                }
                let node = self
                    .children_mut(parent)?
                    .remove(old)
                    .ok_or("That entry is no longer on the launcher.")?;
                let digit = self.pick(parent, Some(digit), fixed)?;
                self.children_mut(parent)?.insert(digit, node);
                Ok(Applied {
                    path: at(parent, digit),
                    undo: None,
                })
            }
            Edit::Rename { path, name } => {
                let name = clean_name(&name)?;
                let (last, parent) = path.split_last().ok_or("Choose a group first.")?;
                match self.children_mut(parent)?.get_mut(last) {
                    Some(Node::Group { name: current, .. }) => *current = name,
                    Some(Node::Action { .. }) => return Err("Only groups have a name.".into()),
                    None => return Err("That group is no longer on the launcher.".into()),
                }
                Ok(Applied { path, undo: None })
            }
            Edit::Move {
                path,
                parent: target,
                digit,
            } => {
                let (last, parent) = path.split_last().ok_or("Choose an entry first.")?;
                if target.starts_with(&path) {
                    return Err("A group can't go inside itself.".into());
                }
                if target.as_slice() == parent && digit.is_none_or(|d| d == *last) {
                    return Ok(Applied { path, undo: None });
                }
                let node = self
                    .children_mut(parent)?
                    .remove(last)
                    .ok_or("That entry is no longer on the launcher.")?;
                // Levels of groups above the new place, plus the node's own.
                let above = self.names(&target).len();
                if target.len() != above {
                    return Err("Move it into a group, not an action.".into());
                }
                if above + node.group_levels() > MAX_DEPTH {
                    return Err(format!(
                        "That would put groups more than {MAX_DEPTH} levels deep."
                    ));
                }
                let digit = self.pick(&target, digit, fixed)?;
                self.children_mut(&target)?.insert(digit, node);
                Ok(Applied {
                    path: at(&target, digit),
                    undo: None,
                })
            }
            Edit::Remove { path } => {
                let (last, parent) = path.split_last().ok_or("Choose an entry first.")?;
                let node = self
                    .children_mut(parent)?
                    .remove(last)
                    .ok_or("That entry is no longer on the launcher.")?;
                Ok(Applied {
                    path: path.clone(),
                    undo: Some(Edit::Insert {
                        parent: parent.to_vec(),
                        digit: *last,
                        node,
                    }),
                })
            }
            Edit::Insert {
                parent,
                digit,
                node,
            } => {
                // Back on its own key when still free, else the first free one.
                let digit = self
                    .pick(&parent, Some(digit), fixed)
                    .or_else(|_| self.pick(&parent, None, fixed))?;
                self.children_mut(&parent)?.insert(digit, node);
                Ok(Applied {
                    path: at(&parent, digit),
                    undo: None,
                })
            }
        }
    }

    /// Gives a newly approved app its default place: a group named after it,
    /// on a free main-panel key (its old key when free). The last free key
    /// becomes an **Apps** group that collects this app and later ones; with
    /// no room at all the app stays off the launcher. Never moves anything
    /// already there. `None` when the app was handled before (or has nothing
    /// approved yet).
    pub fn place_app(&mut self, app: &NewApp, fixed: &[(u8, String)]) -> Option<Placement> {
        if app.actions.is_empty() || self.placed_apps.contains(&app.id) {
            return None;
        }
        self.placed_apps.push(app.id.clone());
        // Already on the launcher (for example re-paired after Remove).
        if self
            .refs()
            .iter()
            .any(|r| matches!(r, ActionRef::Integration { app_id, .. } if *app_id == app.id))
        {
            return None;
        }
        let mut children = BTreeMap::new();
        for (digit, (id, label)) in CHILD_KEYS.zip(&app.actions) {
            children.insert(
                digit,
                Node::action(
                    ActionRef::Integration {
                        app_id: app.id.clone(),
                        action_id: id.clone(),
                    },
                    &short_name(label, id),
                ),
            );
        }
        let group = Node::Group {
            name: short_name(&app.name, &app.id),
            children,
        };
        let free = self.free_digits(&[], fixed);
        let apps_key = self.root.iter().find_map(|(digit, node)| {
            matches!(node, Node::Group { name, .. } if name == APPS_GROUP).then_some(*digit)
        });
        if free.len() > 1 || (free.len() == 1 && apps_key.is_some()) {
            let digit = app
                .preferred_key
                .filter(|key| free.contains(key))
                .unwrap_or(free[0]);
            self.root.insert(digit, group);
            return Some(Placement::Root(digit));
        }
        let apps_key = match (apps_key, free.first()) {
            (Some(key), _) => key,
            (None, Some(&key)) => {
                self.root.insert(key, Node::group(APPS_GROUP));
                key
            }
            (None, None) => return Some(Placement::NotPlaced),
        };
        let inner = self.free_digits(&[apps_key], fixed);
        match inner.first() {
            Some(&digit) => {
                self.children_mut(&[apps_key]).ok()?.insert(digit, group);
                Some(Placement::InApps(apps_key, digit))
            }
            None => Some(Placement::NotPlaced),
        }
    }

    /// Default places for every app not handled yet. True when anything changed.
    pub fn place_new_apps(&mut self, apps: &[NewApp], fixed: &[(u8, String)]) -> bool {
        let before = self.clone();
        for app in apps {
            self.place_app(app, fixed);
        }
        *self != before
    }

    /// Forgets that an app was placed, so pairing it again after Remove
    /// gives it a place again if its entries are gone by then.
    pub fn forget_app(&mut self, app_id: &str) -> bool {
        let before = self.placed_apps.len();
        self.placed_apps.retain(|id| id != app_id);
        self.placed_apps.len() != before
    }
}

// ---------------------------------------------------------------------------
// The file in the profile

/// Read-modify-write of the tree is serialized in this process: the launcher
/// and the main window share it.
static WRITE: Mutex<()> = Mutex::new(());

#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
}

impl Store {
    pub fn new(profile_dir: &Path) -> Self {
        Self {
            path: profile_dir.join(TREE_FILE),
        }
    }

    /// The saved tree; a missing file is an empty tree. A file that cannot be
    /// read is reported and never overwritten.
    pub fn load(&self) -> Result<LauncherTree, String> {
        match std::fs::read(&self.path) {
            Ok(bytes) => serde_json::from_slice::<LauncherTree>(&bytes)
                .ok()
                .filter(|tree| tree.validate().is_ok())
                .ok_or_else(|| {
                    format!(
                        "{} could not be read. Fix or delete it to edit the launcher.",
                        TREE_FILE
                    )
                }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(LauncherTree::default())
            }
            Err(_) => Err(format!("{TREE_FILE} could not be opened.")),
        }
    }

    fn save(&self, tree: &LauncherTree) -> Result<(), String> {
        let fail = || "Could not save the launcher.".to_owned();
        let bytes = serde_json::to_vec_pretty(tree).map_err(|_| fail())?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|_| fail())?;
        }
        let temp = self.path.with_extension("json.tmp");
        std::fs::write(&temp, bytes).map_err(|_| fail())?;
        std::fs::rename(&temp, &self.path).map_err(|_| fail())
    }

    /// Loads, changes and saves (only when something changed).
    pub fn update<T>(
        &self,
        change: impl FnOnce(&mut LauncherTree) -> Result<T, String>,
    ) -> Result<T, String> {
        let _guard = WRITE.lock().unwrap_or_else(|e| e.into_inner());
        let mut tree = self.load()?;
        let before = tree.clone();
        let result = change(&mut tree)?;
        if tree != before {
            self.save(&tree)?;
        }
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// What is available right now, and what the launcher shows

/// One action an app lists now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogAction {
    pub id: String,
    pub label: String,
    pub approved: bool,
    pub when: When,
    /// Whether it applies in the app's current lock state.
    pub applies: bool,
}

/// A paired app as the launcher sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogApp {
    pub id: String,
    pub name: String,
    /// Why none of its actions work now (not running, hidden, ...).
    pub unavailable: Option<String>,
    pub actions: Vec<CatalogAction>,
}

/// Everything an action entry can point at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Catalog {
    pub apps: Vec<CatalogApp>,
    /// Saved HTTP actions: (id, name).
    pub http_actions: Vec<(String, String)>,
}

/// What pressing a live action entry does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fire {
    Integration {
        app_id: String,
        app_name: String,
        action_id: String,
    },
    HttpAction {
        id: String,
    },
}

/// An entry resolved against the catalog.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub label: String,
    /// What it fires, or why it does nothing now.
    pub fire: Result<Fire, String>,
}

impl Catalog {
    pub fn resolve(&self, target: &ActionRef, saved_label: &str) -> Resolved {
        let fallback = |id: &str| {
            if saved_label.is_empty() {
                id.to_owned()
            } else {
                saved_label.to_owned()
            }
        };
        match target {
            ActionRef::Integration { app_id, action_id } => {
                let Some(app) = self.apps.iter().find(|a| &a.id == app_id) else {
                    return Resolved {
                        label: fallback(action_id),
                        fire: Err("app removed".into()),
                    };
                };
                let action = app.actions.iter().find(|a| &a.id == action_id);
                let label = action.map_or_else(|| fallback(action_id), |a| a.label.clone());
                let fire = match (&app.unavailable, action) {
                    (Some(reason), _) => Err(reason.clone()),
                    (None, None) => Err("no longer offered".into()),
                    (None, Some(a)) if !a.approved => Err("not approved".into()),
                    (None, Some(a)) if !a.applies => Err(match a.when {
                        When::Locked => "only while locked".into(),
                        _ => "only while unlocked".into(),
                    }),
                    (None, Some(_)) => Ok(Fire::Integration {
                        app_id: app.id.clone(),
                        app_name: app.name.clone(),
                        action_id: action_id.clone(),
                    }),
                };
                Resolved { label, fire }
            }
            ActionRef::HttpAction { id } => {
                match self.http_actions.iter().find(|(action, _)| action == id) {
                    Some((_, name)) => Resolved {
                        label: name.clone(),
                        fire: Ok(Fire::HttpAction { id: id.clone() }),
                    },
                    None => Resolved {
                        label: fallback("Action"),
                        fire: Err("action deleted".into()),
                    },
                }
            }
        }
    }
}

/// What a key in a group panel does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeChoice {
    OpenGroup,
    Fire(Fire),
    /// Nothing there, or an entry that is unavailable now.
    Nothing,
}

/// One group panel, ready for the overlay and the keyboard hook.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TreePanel {
    pub title: String,
    pub hint: String,
    pub rows: Vec<(u8, String)>,
    /// Rows shown greyed: they do nothing now.
    pub dimmed: Vec<u8>,
    /// Keys that do something, and those that open a group (stay open).
    pub keys: Vec<u8>,
    pub stay: Vec<u8>,
}

/// The tree as the launcher shows it this time it opens.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LauncherView {
    tree: LauncherTree,
    catalog: Catalog,
    /// Main-panel keys other entries use now; tree entries there are hidden.
    fixed: Vec<u8>,
}

fn row_label(node: &Node, catalog: &Catalog) -> (String, bool) {
    match node {
        Node::Group { name, .. } => (format!("{name} \u{203a}"), true),
        Node::Action { target, label } => {
            let resolved = catalog.resolve(target, label);
            match resolved.fire {
                Ok(_) => (resolved.label, true),
                Err(reason) => (format!("{} ({reason})", resolved.label), false),
            }
        }
    }
}

impl LauncherView {
    pub fn new(tree: LauncherTree, catalog: Catalog, fixed: Vec<u8>) -> Self {
        Self {
            tree,
            catalog,
            fixed,
        }
    }

    fn visible_root(&self) -> impl Iterator<Item = (&u8, &Node)> {
        self.tree
            .root
            .iter()
            .filter(|(digit, _)| !self.fixed.contains(digit))
    }

    /// Rows to add to the main panel.
    pub fn main_rows(&self) -> Vec<(u8, String)> {
        self.visible_root()
            .map(|(digit, node)| (*digit, row_label(node, &self.catalog).0))
            .collect()
    }

    /// Main-panel keys whose entry does nothing now.
    pub fn dead_slots(&self) -> Vec<u8> {
        self.visible_root()
            .filter(|(_, node)| !row_label(node, &self.catalog).1)
            .map(|(digit, _)| *digit)
            .collect()
    }

    /// Main-panel keys that open a group, with that panel's keys, for the
    /// keyboard hook.
    pub fn hook_slots(&self) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        self.visible_root()
            .filter(|(_, node)| matches!(node, Node::Group { .. }))
            .filter_map(|(digit, _)| {
                let panel = self.panel(&[*digit])?;
                Some((*digit, panel.keys, panel.stay))
            })
            .collect()
    }

    /// The group at `path`, when it is on the launcher now.
    fn group(&self, path: &[u8]) -> Option<(&str, &BTreeMap<u8, Node>)> {
        if path.first().is_none_or(|digit| self.fixed.contains(digit)) {
            return None;
        }
        match self.tree.node(path)? {
            Node::Group { name, children } => Some((name, children)),
            Node::Action { .. } => None,
        }
    }

    pub fn panel(&self, path: &[u8]) -> Option<TreePanel> {
        let (_, children) = self.group(path)?;
        let mut panel = TreePanel {
            title: self.tree.names(path).join(" \u{203a} "),
            hint: "Backspace to go back".into(),
            rows: Vec::new(),
            dimmed: Vec::new(),
            keys: Vec::new(),
            stay: Vec::new(),
        };
        for (digit, node) in children {
            let (label, live) = row_label(node, &self.catalog);
            panel.rows.push((*digit, label));
            if live {
                panel.keys.push(*digit);
                if matches!(node, Node::Group { .. }) {
                    panel.stay.push(*digit);
                }
            } else {
                panel.dimmed.push(*digit);
            }
        }
        Some(panel)
    }

    fn fire_of(&self, node: &Node) -> TreeChoice {
        match node {
            Node::Group { .. } => TreeChoice::OpenGroup,
            Node::Action { target, label } => match self.catalog.resolve(target, label).fire {
                Ok(fire) => TreeChoice::Fire(fire),
                Err(_) => TreeChoice::Nothing,
            },
        }
    }

    /// What `key` does in the group panel at `path`.
    pub fn choice(&self, path: &[u8], key: u8) -> TreeChoice {
        self.group(path)
            .and_then(|(_, children)| children.get(&key))
            .map_or(TreeChoice::Nothing, |node| self.fire_of(node))
    }

    /// What a main-panel key does, when the tree owns it.
    pub fn root_choice(&self, key: u8) -> Option<TreeChoice> {
        if self.fixed.contains(&key) {
            return None;
        }
        self.tree.root.get(&key).map(|node| self.fire_of(node))
    }
}

/// Main-panel keys the tree cannot use, with what uses them: saved actions
/// with their own key, Messages (and promoted contacts), Investigations.
pub fn fixed_rows(
    actions: &[phorminx_assistant::ActionConfig],
    layout: &crate::launcher_messaging::LauncherLayout,
    investigations_key: Option<u8>,
) -> Vec<(u8, String)> {
    actions
        .iter()
        .filter_map(|a| a.launcher_slot.map(|slot| (slot, a.name.clone())))
        .chain(layout.main_rows())
        .chain(investigations_key.map(|key| (key, "Investigations".to_owned())))
        .collect()
}

/// Everything entries can point at now: paired apps from the integrations
/// service's last check, and the saved HTTP actions.
pub fn catalog(
    integrations: &crate::integrations::Service,
    actions: &[phorminx_assistant::ActionConfig],
) -> Catalog {
    Catalog {
        apps: integrations.catalog_apps(),
        http_actions: actions
            .iter()
            .map(|action| (action.id.clone(), action.name.clone()))
            .collect(),
    }
}

/// Gives newly approved apps their default place and returns the tree. A file
/// that cannot be read leaves the launcher without groups (it is reported on
/// the Launcher page).
pub fn place_and_load(
    store: &Store,
    integrations: &crate::integrations::Service,
    fixed: &[(u8, String)],
) -> Result<LauncherTree, String> {
    let candidates = integrations.placement_candidates();
    store.update(|tree| {
        tree.place_new_apps(&candidates, fixed);
        Ok(tree.clone())
    })
}

/// The launcher's view as it opens. Only reads files and the service's last
/// results; never waits on the network.
pub fn load_view(
    store: &Store,
    integrations: &crate::integrations::Service,
    actions: &[phorminx_assistant::ActionConfig],
    fixed: &[(u8, String)],
) -> LauncherView {
    let tree = place_and_load(store, integrations, fixed).unwrap_or_default();
    LauncherView::new(
        tree,
        catalog(integrations, actions),
        fixed.iter().map(|(key, _)| *key).collect(),
    )
}

#[cfg(test)]
#[path = "launcher_tree_tests.rs"]
mod tests;
