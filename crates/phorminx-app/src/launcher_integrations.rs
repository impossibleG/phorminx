//! What the launcher shows for integrations. Each paired, running app with
//! approved actions takes a free main-panel key 3-9 (its preferred one when
//! free) after saved actions, Messages and Investigations. Its key opens a
//! second panel listing its actions on 1-9, Lock first. When there are more
//! apps than free keys, one **Integrations** key opens a list of the apps
//! first. Only names and labels reach the overlay.

use crate::integrations::LauncherApp;

/// Which integrations panel is showing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntegrationPanel {
    /// The app list behind the shared Integrations key.
    List,
    /// One app's actions (index into the apps).
    App(usize),
}

/// What a key in an integrations panel does.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IntegrationChoice {
    OpenApp(usize),
    Trigger {
        app_id: String,
        app_name: String,
        action_id: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LauncherIntegrations {
    pub apps: Vec<LauncherApp>,
    /// (main-panel key, app index), one per app when there is room.
    keys: Vec<(u8, usize)>,
    /// The shared Integrations key when the apps do not all fit.
    list_key: Option<u8>,
}

impl LauncherIntegrations {
    /// Places the apps around the main-panel keys already `taken`.
    pub fn layout(apps: Vec<LauncherApp>, taken: &[u8]) -> Self {
        let free: Vec<u8> = (3..=9).filter(|key| !taken.contains(key)).collect();
        let mut layout = Self {
            apps,
            keys: Vec::new(),
            list_key: None,
        };
        if layout.apps.is_empty() || free.is_empty() {
            return layout;
        }
        if layout.apps.len() > free.len() {
            layout.list_key = Some(free[0]);
            return layout;
        }
        let mut used: Vec<u8> = Vec::new();
        let mut placed: Vec<Option<u8>> = vec![None; layout.apps.len()];
        // Preferred keys first, so one app's choice is not taken by another's
        // fallback.
        for (index, app) in layout.apps.iter().enumerate() {
            if let Some(key) = app.preferred_key
                && free.contains(&key)
                && !used.contains(&key)
            {
                placed[index] = Some(key);
                used.push(key);
            }
        }
        for slot in placed.iter_mut().filter(|slot| slot.is_none()) {
            let key = free
                .iter()
                .copied()
                .find(|key| !used.contains(key))
                .expect("there are at least as many free keys as apps");
            *slot = Some(key);
            used.push(key);
        }
        layout.keys = placed
            .into_iter()
            .enumerate()
            .filter_map(|(index, key)| key.map(|key| (key, index)))
            .collect();
        layout.keys.sort_unstable();
        layout
    }

    /// Rows to add to the main panel.
    pub fn main_rows(&self) -> Vec<(u8, String)> {
        match self.list_key {
            Some(key) => vec![(key, "Integrations".to_owned())],
            None => self
                .keys
                .iter()
                .map(|(key, index)| (*key, self.apps[*index].name.clone()))
                .collect(),
        }
    }

    /// Main-panel keys that open an integrations panel, with the keys that
    /// panel answers to and those that keep it open, for the keyboard hook.
    pub fn hook_slots(&self) -> Vec<(u8, Vec<u8>, Vec<u8>)> {
        self.main_rows()
            .into_iter()
            .filter_map(|(key, _)| {
                let panel = self.first_panel(key)?;
                let (keys, stay) = self.keys(panel);
                Some((key, keys, stay))
            })
            .collect()
    }

    /// The panel a main-panel key opens.
    pub fn first_panel(&self, key: u8) -> Option<IntegrationPanel> {
        if self.list_key == Some(key) {
            return Some(IntegrationPanel::List);
        }
        self.keys
            .iter()
            .find(|(slot, _)| *slot == key)
            .map(|(_, index)| IntegrationPanel::App(*index))
    }

    pub fn title(&self, panel: IntegrationPanel) -> String {
        match panel {
            IntegrationPanel::List => "Integrations".to_owned(),
            IntegrationPanel::App(index) => self
                .apps
                .get(index)
                .map(|app| app.name.clone())
                .unwrap_or_default(),
        }
    }

    pub fn hint(&self, panel: IntegrationPanel) -> &'static str {
        match panel {
            IntegrationPanel::List => "Choose an app",
            IntegrationPanel::App(_) => "Choose an action",
        }
    }

    /// Rows in display order.
    pub fn rows(&self, panel: IntegrationPanel) -> Vec<(u8, String)> {
        match panel {
            IntegrationPanel::List => (1u8..=9)
                .zip(&self.apps)
                .map(|(key, app)| (key, app.name.clone()))
                .collect(),
            IntegrationPanel::App(index) => self
                .apps
                .get(index)
                .map(|app| {
                    (1u8..=9)
                        .zip(&app.actions)
                        .map(|(key, action)| (key, action.label.clone()))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// Keys the panel answers to, and those that keep it open.
    pub fn keys(&self, panel: IntegrationPanel) -> (Vec<u8>, Vec<u8>) {
        let keys: Vec<u8> = self.rows(panel).into_iter().map(|(key, _)| key).collect();
        let stay = match panel {
            IntegrationPanel::List => keys.clone(),
            IntegrationPanel::App(_) => Vec::new(),
        };
        (keys, stay)
    }

    pub fn choice(&self, panel: IntegrationPanel, key: u8) -> Option<IntegrationChoice> {
        let position = usize::from(key).checked_sub(1)?;
        match panel {
            IntegrationPanel::List => {
                (position < self.apps.len().min(9)).then_some(IntegrationChoice::OpenApp(position))
            }
            IntegrationPanel::App(index) => {
                let app = self.apps.get(index)?;
                let action = app.actions.get(position)?;
                Some(IntegrationChoice::Trigger {
                    app_id: app.id.clone(),
                    app_name: app.name.clone(),
                    action_id: action.id.clone(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::{ActionInfo, When};

    fn app(id: &str, preferred: Option<u8>, actions: &[&str]) -> LauncherApp {
        LauncherApp {
            id: id.into(),
            name: id.to_uppercase(),
            preferred_key: preferred,
            actions: actions
                .iter()
                .map(|a| ActionInfo {
                    id: (*a).into(),
                    label: format!("{a} label"),
                    when: When::Always,
                })
                .collect(),
        }
    }

    #[test]
    fn each_app_takes_its_preferred_or_the_next_free_key() {
        let layout = LauncherIntegrations::layout(
            vec![
                app("notes", None, &["add"]),
                app("vault", Some(5), &["lock"]),
            ],
            &[3, 9],
        );
        assert_eq!(
            layout.main_rows(),
            vec![(4, "NOTES".to_owned()), (5, "VAULT".to_owned())]
        );
        assert_eq!(layout.first_panel(5), Some(IntegrationPanel::App(1)));
        assert_eq!(layout.first_panel(3), None);
        // A taken preferred key falls back to a free one.
        let layout = LauncherIntegrations::layout(vec![app("vault", Some(3), &["lock"])], &[3]);
        assert_eq!(layout.main_rows(), vec![(4, "VAULT".to_owned())]);
    }

    #[test]
    fn too_many_apps_share_one_integrations_key() {
        let apps = vec![
            app("a", None, &["x"]),
            app("b", None, &["x"]),
            app("c", None, &["x"]),
        ];
        let layout = LauncherIntegrations::layout(apps, &[3, 4, 5, 6, 7]);
        assert_eq!(layout.main_rows(), vec![(8, "Integrations".to_owned())]);
        let panel = layout.first_panel(8).unwrap();
        assert_eq!(panel, IntegrationPanel::List);
        assert_eq!(layout.rows(panel).len(), 3);
        assert_eq!(layout.keys(panel), (vec![1, 2, 3], vec![1, 2, 3]));
        assert_eq!(layout.choice(panel, 2), Some(IntegrationChoice::OpenApp(1)));
        assert_eq!(layout.choice(panel, 4), None);
        assert_eq!(layout.hook_slots(), vec![(8, vec![1, 2, 3], vec![1, 2, 3])]);
        // No key at all: nothing is shown.
        let full =
            LauncherIntegrations::layout(vec![app("a", None, &["x"])], &[3, 4, 5, 6, 7, 8, 9]);
        assert!(full.main_rows().is_empty() && full.hook_slots().is_empty());
    }

    #[test]
    fn an_app_panel_lists_actions_and_triggers_them() {
        let layout = LauncherIntegrations::layout(vec![app("vault", None, &["lock", "save"])], &[]);
        let panel = layout.first_panel(3).unwrap();
        assert_eq!(layout.title(panel), "VAULT");
        assert_eq!(
            layout.rows(panel),
            vec![(1, "lock label".to_owned()), (2, "save label".to_owned())]
        );
        assert_eq!(layout.keys(panel), (vec![1, 2], vec![]));
        assert_eq!(
            layout.choice(panel, 1),
            Some(IntegrationChoice::Trigger {
                app_id: "vault".into(),
                app_name: "VAULT".into(),
                action_id: "lock".into()
            })
        );
        assert_eq!(layout.choice(panel, 0), None);
        assert_eq!(layout.choice(panel, 3), None);
        assert_eq!(layout.hook_slots(), vec![(3, vec![1, 2], vec![])]);
    }

    #[test]
    fn no_apps_no_rows() {
        let layout = LauncherIntegrations::layout(Vec::new(), &[]);
        assert!(layout.main_rows().is_empty());
        assert!(layout.hook_slots().is_empty());
    }
}
