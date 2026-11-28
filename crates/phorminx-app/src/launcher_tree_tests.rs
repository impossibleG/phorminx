use super::*;

fn fixed() -> Vec<(u8, String)> {
    vec![(3, "Messages".into()), (4, "Investigations".into())]
}

fn vault_ref(action: &str) -> ActionRef {
    ActionRef::Integration {
        app_id: "vault".into(),
        action_id: action.into(),
    }
}

fn new_app(id: &str, preferred: Option<u8>, actions: &[&str]) -> NewApp {
    NewApp {
        id: id.into(),
        name: id.to_uppercase(),
        preferred_key: preferred,
        actions: actions
            .iter()
            .map(|a| ((*a).to_owned(), format!("{a} label")))
            .collect(),
    }
}

fn catalog() -> Catalog {
    let action = |id: &str, label: &str, approved: bool, applies: bool, when: When| CatalogAction {
        id: id.into(),
        label: label.into(),
        approved,
        when,
        applies,
    };
    Catalog {
        apps: vec![
            CatalogApp {
                id: "vault".into(),
                name: "Vault".into(),
                unavailable: None,
                actions: vec![
                    action("lock", "Lock now", true, true, When::Always),
                    action("unlock", "Unlock", true, false, When::Locked),
                    action("open", "Open vault", false, true, When::Always),
                ],
            },
            CatalogApp {
                id: "notes".into(),
                name: "Notes".into(),
                unavailable: Some("not running".into()),
                actions: vec![action("add", "Add note", true, true, When::Always)],
            },
        ],
        http_actions: vec![("a1".into(), "Send to Slack".into())],
    }
}

fn add_group(tree: &mut LauncherTree, parent: &[u8], digit: u8, name: &str) -> Vec<u8> {
    tree.apply(
        Edit::AddGroup {
            parent: parent.to_vec(),
            digit: Some(digit),
            name: name.into(),
        },
        &fixed(),
    )
    .unwrap()
    .path
}

fn add_action(tree: &mut LauncherTree, parent: &[u8], digit: u8, target: ActionRef) -> Vec<u8> {
    tree.apply(
        Edit::AddAction {
            parent: parent.to_vec(),
            digit: Some(digit),
            target,
            label: String::new(),
        },
        &fixed(),
    )
    .unwrap()
    .path
}

#[test]
fn round_trips_through_json_with_versioned_file() {
    let mut tree = LauncherTree::default();
    let work = add_group(&mut tree, &[], 5, "Work");
    add_action(&mut tree, &work, 2, vault_ref("lock"));
    add_action(&mut tree, &[], 6, ActionRef::HttpAction { id: "a1".into() });
    let json = serde_json::to_string(&tree).unwrap();
    assert!(json.contains(r#""v":1"#), "{json}");
    assert!(json.contains(r#""kind":"group""#) && json.contains(r#""type":"integration""#));
    let back: LauncherTree = serde_json::from_str(&json).unwrap();
    assert_eq!(back, tree);

    let profile = tempfile::tempdir().unwrap();
    let store = Store::new(profile.path());
    assert_eq!(store.load().unwrap(), LauncherTree::default());
    store
        .update(|t| {
            *t = tree.clone();
            Ok(())
        })
        .unwrap();
    assert_eq!(store.load().unwrap(), tree);
    // A broken or newer file is reported and never overwritten.
    std::fs::write(profile.path().join(TREE_FILE), r#"{"v":2,"root":{}}"#).unwrap();
    assert!(store.load().is_err());
    assert!(store.update(|_| Ok(())).is_err());
    assert!(
        std::fs::read_to_string(profile.path().join(TREE_FILE))
            .unwrap()
            .contains(r#""v":2"#)
    );
}

#[test]
fn keys_must_be_free_and_in_range() {
    let mut tree = LauncherTree::default();
    let group = |parent: &[u8], digit: Option<u8>| Edit::AddGroup {
        parent: parent.to_vec(),
        digit,
        name: "G".into(),
    };
    // Keys other entries use, and keys outside 3-9 on the main panel.
    for (digit, error) in [
        (3, "Key 3 is used by Messages."),
        (4, "Key 4 is used by Investigations."),
        (2, "Choose a key from 3 to 9."),
        (10, "Choose a key from 3 to 9."),
    ] {
        assert_eq!(
            tree.apply(group(&[], Some(digit)), &fixed()),
            Err(error.into())
        );
    }
    assert_eq!(
        tree.apply(group(&[], None), &fixed()).unwrap().path,
        vec![5]
    );
    assert_eq!(
        tree.apply(group(&[], Some(5)), &fixed()),
        Err("Key 5 is already used here.".into())
    );
    // Inside a group, 1-9 are all free.
    assert_eq!(
        tree.apply(group(&[5], None), &fixed()).unwrap().path,
        vec![5, 1]
    );
    assert_eq!(
        tree.apply(group(&[5], Some(0)), &fixed()),
        Err("Choose a key from 1 to 9.".into())
    );
    assert_eq!(tree.free_digits(&[], &fixed()), vec![6, 7, 8, 9]);
    assert_eq!(
        tree.free_digits(&[5], &fixed()),
        (2..=9).collect::<Vec<_>>()
    );
    // Change a key: only to a free one.
    assert_eq!(
        tree.apply(
            Edit::SetDigit {
                path: vec![5],
                digit: 3
            },
            &fixed()
        ),
        Err("Key 3 is used by Messages.".into())
    );
    let moved = tree
        .apply(
            Edit::SetDigit {
                path: vec![5],
                digit: 9,
            },
            &fixed(),
        )
        .unwrap();
    assert_eq!(moved.path, vec![9]);
    assert!(tree.node(&[9, 1]).is_some() && tree.node(&[5]).is_none());
    // A full group says so.
    for _ in 2..=9 {
        tree.apply(group(&[9], None), &fixed()).unwrap();
    }
    assert_eq!(
        tree.apply(group(&[9], None), &fixed()),
        Err("This group is full: it has an entry on every key.".into())
    );
}

#[test]
fn groups_need_names_and_nest_at_most_four_deep() {
    let mut tree = LauncherTree::default();
    for name in ["", "   ", &"x".repeat(41)] {
        assert!(
            tree.apply(
                Edit::AddGroup {
                    parent: vec![],
                    digit: None,
                    name: name.into()
                },
                &fixed()
            )
            .is_err(),
            "{name:?}"
        );
    }
    let a = add_group(&mut tree, &[], 5, "  A  ");
    assert_eq!(tree.names(&a), vec!["A"]);
    let b = add_group(&mut tree, &a, 1, "B");
    let c = add_group(&mut tree, &b, 1, "C");
    let d = add_group(&mut tree, &c, 1, "D");
    assert_eq!(d, vec![5, 1, 1, 1]);
    // A fifth level is refused; an action at the fourth level is fine.
    assert_eq!(
        tree.apply(
            Edit::AddGroup {
                parent: d.clone(),
                digit: None,
                name: "E".into()
            },
            &fixed()
        ),
        Err("Groups can go at most 4 levels deep.".into())
    );
    add_action(&mut tree, &d, 1, vault_ref("lock"));
    assert!(tree.validate().is_ok());
    // Rename checks the name too and only applies to groups.
    assert!(
        tree.apply(
            Edit::Rename {
                path: b.clone(),
                name: " ".into()
            },
            &fixed()
        )
        .is_err()
    );
    tree.apply(
        Edit::Rename {
            path: b.clone(),
            name: "Tools".into(),
        },
        &fixed(),
    )
    .unwrap();
    assert_eq!(tree.names(&c), vec!["A", "Tools", "C"]);
    assert_eq!(
        tree.apply(
            Edit::Rename {
                path: vec![5, 1, 1, 1, 1],
                name: "X".into()
            },
            &fixed()
        ),
        Err("Only groups have a name.".into())
    );
    // A hand-edited file breaking the rules does not load.
    let mut deep = tree.clone();
    if let Some(Node::Group { children, .. }) = deep.root.get_mut(&5) {
        children.insert(0, Node::group("Zero"));
    }
    assert!(deep.validate().is_err());
}

#[test]
fn moving_keeps_depth_and_never_goes_inside_itself() {
    let mut tree = LauncherTree::default();
    let a = add_group(&mut tree, &[], 5, "A");
    let b = add_group(&mut tree, &a, 1, "B");
    let c = add_group(&mut tree, &b, 1, "C");
    let other = add_group(&mut tree, &[], 6, "Other");
    let deep = add_group(&mut tree, &other, 1, "Deep");
    let deeper = add_group(&mut tree, &deep, 1, "Deeper");
    let lock = add_action(&mut tree, &[], 7, vault_ref("lock"));

    let error = tree.apply(
        Edit::Move {
            path: a.clone(),
            parent: c.clone(),
            digit: None,
        },
        &fixed(),
    );
    assert_eq!(error, Err("A group can't go inside itself.".into()));
    // Other (3 levels) into C (level 3) would be 6 levels deep.
    let error = tree.apply(
        Edit::Move {
            path: other.clone(),
            parent: c.clone(),
            digit: None,
        },
        &fixed(),
    );
    assert_eq!(
        error,
        Err("That would put groups more than 4 levels deep.".into())
    );
    // Into an action is refused.
    assert!(
        tree.apply(
            Edit::Move {
                path: a.clone(),
                parent: lock.clone(),
                digit: None
            },
            &fixed()
        )
        .is_err()
    );
    // An action two levels down, then back out to the main panel.
    let moved = tree
        .apply(
            Edit::Move {
                path: lock.clone(),
                parent: deeper.clone(),
                digit: Some(4),
            },
            &fixed(),
        )
        .unwrap();
    assert_eq!(moved.path, vec![6, 1, 1, 4]);
    assert!(tree.node(&lock).is_none());
    let back = tree
        .apply(
            Edit::Move {
                path: moved.path,
                parent: vec![],
                digit: None,
            },
            &fixed(),
        )
        .unwrap();
    assert_eq!(back.path, vec![7]);
    // A whole group moves with its entries.
    let moved = tree
        .apply(
            Edit::Move {
                path: deep.clone(),
                parent: a.clone(),
                digit: None,
            },
            &fixed(),
        )
        .unwrap();
    assert_eq!(moved.path, vec![5, 2]);
    assert_eq!(tree.names(&[5, 2, 1]), vec!["A", "Deep", "Deeper"]);
}

#[test]
fn removing_can_be_undone_on_the_same_or_next_free_key() {
    let mut tree = LauncherTree::default();
    let work = add_group(&mut tree, &[], 5, "Work");
    add_action(&mut tree, &work, 1, vault_ref("lock"));
    let before = tree.clone();
    let removed = tree
        .apply(Edit::Remove { path: work.clone() }, &fixed())
        .unwrap();
    assert!(tree.root.is_empty());
    let undo = removed.undo.unwrap();
    tree.apply(undo.clone(), &fixed()).unwrap();
    assert_eq!(tree, before);
    // When its key was taken meanwhile it comes back on the first free one.
    tree.apply(Edit::Remove { path: work }, &fixed()).unwrap();
    add_group(&mut tree, &[], 5, "Someone else");
    assert_eq!(tree.apply(undo, &fixed()).unwrap().path, vec![6]);
    assert_eq!(tree.names(&[6]), vec!["Work"]);
}

#[test]
fn stale_entries_stay_greyed_with_a_reason_and_do_nothing() {
    let mut tree = LauncherTree::default();
    let work = add_group(&mut tree, &[], 5, "Work");
    add_action(&mut tree, &work, 1, vault_ref("lock"));
    add_action(&mut tree, &work, 2, vault_ref("unlock"));
    add_action(&mut tree, &work, 3, vault_ref("open"));
    add_action(&mut tree, &work, 4, vault_ref("wipe"));
    add_action(
        &mut tree,
        &work,
        5,
        ActionRef::Integration {
            app_id: "notes".into(),
            action_id: "add".into(),
        },
    );
    add_action(
        &mut tree,
        &work,
        6,
        ActionRef::Integration {
            app_id: "gone".into(),
            action_id: "x".into(),
        },
    );
    add_action(
        &mut tree,
        &work,
        7,
        ActionRef::HttpAction { id: "a1".into() },
    );
    add_action(
        &mut tree,
        &work,
        8,
        ActionRef::HttpAction {
            id: "deleted".into(),
        },
    );
    let view = LauncherView::new(tree, catalog(), vec![3, 4]);
    let panel = view.panel(&[5]).unwrap();
    assert_eq!(panel.title, "Work");
    assert_eq!(
        panel.rows,
        vec![
            (1, "Lock now".to_owned()),
            (2, "Unlock (only while locked)".to_owned()),
            (3, "Open vault (not approved)".to_owned()),
            (4, "wipe (no longer offered)".to_owned()),
            (5, "Add note (not running)".to_owned()),
            (6, "x (app removed)".to_owned()),
            (7, "Send to Slack".to_owned()),
            (8, "Action (action deleted)".to_owned()),
        ]
    );
    assert_eq!(panel.dimmed, vec![2, 3, 4, 5, 6, 8]);
    assert_eq!(
        (panel.keys.clone(), panel.stay.clone()),
        (vec![1, 7], vec![])
    );
    assert_eq!(view.choice(&[5], 2), TreeChoice::Nothing);
    assert_eq!(view.choice(&[5], 9), TreeChoice::Nothing);
    assert_eq!(
        view.choice(&[5], 1),
        TreeChoice::Fire(Fire::Integration {
            app_id: "vault".into(),
            app_name: "Vault".into(),
            action_id: "lock".into()
        })
    );
    assert_eq!(
        view.choice(&[5], 7),
        TreeChoice::Fire(Fire::HttpAction { id: "a1".into() })
    );
}

#[test]
fn the_main_panel_shows_root_entries_and_hides_those_on_taken_keys() {
    let mut tree = LauncherTree::default();
    let work = add_group(&mut tree, &[], 5, "Work");
    let tools = add_group(&mut tree, &work, 2, "Tools");
    add_action(&mut tree, &tools, 1, vault_ref("lock"));
    add_action(&mut tree, &[], 6, vault_ref("unlock"));
    add_action(&mut tree, &[], 7, ActionRef::HttpAction { id: "a1".into() });
    // Messages later moved to key 7: the tree entry there steps aside.
    let view = LauncherView::new(tree, catalog(), vec![3, 4, 7]);
    assert_eq!(
        view.main_rows(),
        vec![
            (5, "Work \u{203a}".to_owned()),
            (6, "Unlock (only while locked)".to_owned())
        ]
    );
    assert_eq!(view.dead_slots(), vec![6]);
    assert_eq!(view.hook_slots(), vec![(5, vec![2], vec![2])]);
    assert_eq!(view.root_choice(6), Some(TreeChoice::Nothing));
    assert_eq!(view.root_choice(7), None);
    assert_eq!(view.root_choice(5), Some(TreeChoice::OpenGroup));
    assert_eq!(view.choice(&[5], 2), TreeChoice::OpenGroup);
    let nested = view.panel(&[5, 2]).unwrap();
    assert_eq!(nested.title, "Work \u{203a} Tools");
    assert_eq!(nested.hint, "Backspace to go back");
    assert_eq!(nested.rows, vec![(1, "Lock now".to_owned())]);
    assert!(view.panel(&[7]).is_none());
}

#[test]
fn new_apps_get_a_group_on_a_free_key_and_overflow_into_apps() {
    let fixed = fixed();
    let mut tree = LauncherTree::default();
    // Lock first is the caller's order; the group keeps it on 1.
    let vault = new_app("vault", Some(8), &["lock", "save"]);
    assert_eq!(tree.place_app(&vault, &fixed), Some(Placement::Root(8)));
    assert_eq!(
        tree.node(&[8, 1]),
        Some(&Node::action(vault_ref("lock"), "lock label"))
    );
    assert_eq!(tree.names(&[8]), vec!["VAULT"]);
    // Handled once: a group the user deleted stays deleted.
    tree.apply(Edit::Remove { path: vec![8] }, &fixed).unwrap();
    assert_eq!(tree.place_app(&vault, &fixed), None);
    assert!(tree.root.is_empty());
    // Nothing approved yet: nothing placed, asked again later.
    assert_eq!(tree.place_app(&new_app("empty", None, &[]), &fixed), None);
    assert!(!tree.placed_apps.contains(&"empty".to_string()));

    // The user's entries are never moved. Keys 5-8 are taken by apps and the
    // user; the last free key (9) becomes Apps.
    add_group(&mut tree, &[], 6, "Mine");
    for (id, key) in [("a", 5), ("b", 7), ("c", 8)] {
        assert_eq!(
            tree.place_app(&new_app(id, None, &["x"]), &fixed),
            Some(Placement::Root(key))
        );
    }
    assert_eq!(
        tree.place_app(&new_app("d", None, &["x"]), &fixed),
        Some(Placement::InApps(9, 1))
    );
    assert_eq!(tree.names(&[9, 1]), vec!["Apps", "D"]);
    assert_eq!(
        tree.place_app(&new_app("e", None, &["x"]), &fixed),
        Some(Placement::InApps(9, 2))
    );
    assert_eq!(tree.names(&[6]), vec!["Mine"]);
    // Apps full and no key left: not on the launcher.
    for i in 3..=9 {
        tree.place_app(&new_app(&format!("f{i}"), None, &["x"]), &fixed);
    }
    assert_eq!(
        tree.place_app(&new_app("late", None, &["x"]), &fixed),
        Some(Placement::NotPlaced)
    );
    assert!(tree.placed_apps.contains(&"late".to_string()));
    assert!(tree.validate().is_ok());
}

#[test]
fn placement_skips_apps_already_on_the_launcher_and_reports_changes() {
    let fixed = fixed();
    let mut tree = LauncherTree::default();
    add_action(&mut tree, &[], 9, vault_ref("lock"));
    let apps = vec![
        new_app("vault", None, &["lock"]),
        new_app("notes", Some(3), &["add"]),
    ];
    assert!(tree.place_new_apps(&apps, &fixed));
    // Vault was already there; Notes' old key 3 is taken, so the first free one.
    assert_eq!(tree.root.len(), 2);
    assert_eq!(tree.names(&[5]), vec!["NOTES"]);
    assert!(!tree.place_new_apps(&apps, &fixed));
    // After Remove the app may be placed again, if its entries are gone.
    assert!(tree.forget_app("notes"));
    tree.apply(Edit::Remove { path: vec![5] }, &fixed).unwrap();
    assert!(tree.place_new_apps(&apps, &fixed));
    assert_eq!(tree.names(&[5]), vec!["NOTES"]);
    // No main-panel key at all: nothing to do but remember it.
    let full: Vec<(u8, String)> = (3..=9).map(|k| (k, "x".to_string())).collect();
    let mut empty = LauncherTree::default();
    assert_eq!(
        empty.place_app(&new_app("vault", None, &["lock"]), &full),
        Some(Placement::NotPlaced)
    );
    assert!(empty.root.is_empty());
}

#[test]
fn reads_the_documented_file_format() {
    let json = r#"{"v":1,
     "root":{"5":{"kind":"group","name":"Work","children":{
               "1":{"kind":"action","target":{"type":"integration","app_id":"vault","action_id":"lock"},"label":"Lock now"},
               "2":{"kind":"group","name":"Reports","children":{
                 "1":{"kind":"action","target":{"type":"http_action","id":"a1"},"label":""}}}}},
             "6":{"kind":"action","target":{"type":"integration","app_id":"vault","action_id":"save"},"label":"Save secret"}},
     "placed_apps":["vault"]}"#;
    let tree: LauncherTree = serde_json::from_str(json).unwrap();
    assert!(tree.validate().is_ok());
    assert_eq!(tree.names(&[5, 2]), vec!["Work", "Reports"]);
    assert_eq!(
        tree.node(&[5, 2, 1]),
        Some(&Node::action(ActionRef::HttpAction { id: "a1".into() }, ""))
    );
    let bad = json.replace(r#""6":"#, r#""x":"#);
    assert!(serde_json::from_str::<LauncherTree>(&bad).is_err());
}
