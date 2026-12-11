use phorminx_persistence::{Persistence, PersistenceError, PromptDraft};

const NOW: i64 = 2_000_000_000_000;

fn open_temp() -> (tempfile::TempDir, Persistence) {
    let directory = tempfile::tempdir().unwrap();
    let database = Persistence::open(directory.path().join("phorminx.sqlite3")).unwrap();
    (directory, database)
}

fn draft(name: &str, tags: &[&str], body: &str) -> PromptDraft {
    PromptDraft {
        name: name.to_owned(),
        tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
        body: body.to_owned(),
    }
}

#[test]
fn every_save_is_a_version_and_restore_appends_one() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    let id = prompts
        .create(
            &draft(
                "  Meeting   notes ",
                &["#Work", "work", " notes "],
                " Use bullets. ",
            ),
            NOW,
        )
        .unwrap();
    let created = prompts.get(id).unwrap().unwrap();
    assert_eq!(created.name, "Meeting notes");
    assert_eq!(created.tags, ["work", "notes"]);
    assert_eq!(created.body, "Use bullets.");
    assert_eq!(created.version, 1);

    assert!(
        prompts
            .save(
                id,
                &draft("Meeting notes", &["work"], "Use numbered steps."),
                NOW + 1
            )
            .unwrap()
    );
    assert_eq!(
        prompts.get(id).unwrap().unwrap().body,
        "Use numbered steps."
    );
    let versions = prompts.versions(id).unwrap();
    assert_eq!(
        versions
            .iter()
            .map(|version| version.version)
            .collect::<Vec<_>>(),
        [2, 1]
    );

    assert!(prompts.restore(id, 1, NOW + 2).unwrap());
    let restored = prompts.get(id).unwrap().unwrap();
    assert_eq!(restored.body, "Use bullets.");
    assert_eq!(restored.version, 3);
    assert_eq!(restored.tags, ["work"], "restore keeps the current tags");
    assert_eq!(prompts.versions(id).unwrap().len(), 3);
    assert!(!prompts.restore(id, 99, NOW + 3).unwrap());
}

#[test]
fn names_are_unique_and_inputs_are_validated() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    prompts
        .create(&draft("Email", &[], "Write an email."), NOW)
        .unwrap();
    assert!(matches!(
        prompts.create(&draft("email", &[], "Another."), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_name",
            ..
        })
    ));
    assert!(matches!(
        prompts.create(&draft(" ", &[], "Body"), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_name",
            ..
        })
    ));
    assert!(matches!(
        prompts.create(&draft("Use [brackets]", &[], "Body"), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_name",
            ..
        })
    ));
    assert!(matches!(
        prompts.create(&draft("Empty", &[], "  "), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_body",
            ..
        })
    ));
    assert!(matches!(
        prompts.create(&draft("Long", &[], &"x".repeat(32_001)), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_body",
            ..
        })
    ));
}

#[test]
fn delete_removes_the_prompt_and_its_history_and_lists_stay_sorted() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    let zebra = prompts.create(&draft("zebra", &[], "Z"), NOW).unwrap();
    let alpha = prompts.create(&draft("Alpha", &[], "A"), NOW).unwrap();
    prompts
        .save(alpha, &draft("Alpha", &[], "A2"), NOW + 1)
        .unwrap();
    let names = prompts
        .list()
        .unwrap()
        .into_iter()
        .map(|prompt| (prompt.name, prompt.body))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [("Alpha".into(), "A2".into()), ("zebra".into(), "Z".into())]
    );

    assert!(prompts.delete(alpha).unwrap());
    assert!(prompts.get(alpha).unwrap().is_none());
    assert!(prompts.versions(alpha).unwrap().is_empty());
    assert!(
        !prompts
            .save(alpha, &draft("Alpha", &[], "back"), NOW)
            .unwrap()
    );
    assert!(!prompts.delete(alpha).unwrap());
    assert_eq!(prompts.list().unwrap().len(), 1);
    assert!(prompts.get(zebra).unwrap().is_some());
}

#[test]
fn prompts_survive_reopening_the_database() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("phorminx.sqlite3");
    let id = Persistence::open(&path)
        .unwrap()
        .prompts()
        .create(&draft("Kept", &["a"], "Body"), NOW)
        .unwrap();
    let reopened = Persistence::open(&path).unwrap();
    assert_eq!(reopened.prompts().get(id).unwrap().unwrap().name, "Kept");
}

#[test]
fn built_ins_are_seeded_once_and_refreshed_only_while_unedited() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    let shipped = draft(
        "Formatting: Light",
        &["built-in", "dictation"],
        "Fix punctuation.",
    );
    let id = prompts
        .ensure_builtin("format.light", &shipped, NOW)
        .unwrap();
    assert_eq!(
        prompts
            .ensure_builtin("format.light", &shipped, NOW + 1)
            .unwrap(),
        id
    );
    let seeded = prompts.builtin("format.light").unwrap().unwrap();
    assert_eq!(seeded.id, id);
    assert_eq!(seeded.version, 1);
    assert_eq!(seeded.builtin_key.as_deref(), Some("format.light"));
    assert!(!seeded.builtin_edited());
    assert!(prompts.builtin("format.strong").unwrap().is_none());

    // An update ships new text: an unedited built-in follows it.
    let updated = draft("Formatting: Light", &[], "Fix punctuation and spacing.");
    prompts
        .ensure_builtin("format.light", &updated, NOW + 2)
        .unwrap();
    let refreshed = prompts.get(id).unwrap().unwrap();
    assert_eq!(refreshed.body, "Fix punctuation and spacing.");
    assert_eq!(refreshed.version, 2);
    assert_eq!(refreshed.tags, ["built-in", "dictation"]);

    // The user's edit survives the next update; reset brings the new original.
    prompts
        .save(
            id,
            &draft("Formatting: Light", &["built-in"], "Mine."),
            NOW + 3,
        )
        .unwrap();
    assert!(prompts.get(id).unwrap().unwrap().builtin_edited());
    prompts
        .ensure_builtin(
            "format.light",
            &draft("Formatting: Light", &[], "Newest."),
            NOW + 4,
        )
        .unwrap();
    let kept = prompts.get(id).unwrap().unwrap();
    assert_eq!(kept.body, "Mine.");
    assert_eq!(kept.builtin_original.as_deref(), Some("Newest."));
    assert!(prompts.reset_builtin(id, NOW + 5).unwrap());
    let reset = prompts.get(id).unwrap().unwrap();
    assert_eq!(reset.body, "Newest.");
    assert_eq!(reset.version, 4);
    assert!(!reset.builtin_edited());
    // History is kept: the user's version is still there.
    assert!(
        prompts
            .versions(id)
            .unwrap()
            .iter()
            .any(|version| version.body == "Mine.")
    );
}

#[test]
fn built_ins_keep_their_name_cannot_be_deleted_and_avoid_user_names() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    let user = prompts
        .create(&draft("Meeting instructions", &[], "My own."), NOW)
        .unwrap();
    let builtin = prompts
        .ensure_builtin(
            "meeting.default",
            &draft("Meeting instructions", &[], "Help me."),
            NOW,
        )
        .unwrap();
    assert_ne!(user, builtin);
    assert_eq!(
        prompts.get(builtin).unwrap().unwrap().name,
        "Meeting instructions (built-in)"
    );
    assert_eq!(prompts.get(user).unwrap().unwrap().body, "My own.");
    assert!(matches!(
        prompts.save(builtin, &draft("Renamed", &[], "Help me."), NOW),
        Err(PersistenceError::Validation {
            field: "prompt_name",
            ..
        })
    ));
    assert!(matches!(
        prompts.delete(builtin),
        Err(PersistenceError::Validation {
            field: "prompt",
            ..
        })
    ));
    assert!(prompts.get(builtin).unwrap().is_some());
    assert!(!prompts.reset_builtin(user, NOW).unwrap());
    assert!(prompts.delete(user).unwrap());
}

#[test]
fn built_in_columns_are_added_to_an_existing_library() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("phorminx.sqlite3");
    {
        let database = Persistence::open(&path).unwrap();
        database
            .prompts()
            .create(&draft("Old", &[], "Kept."), NOW)
            .unwrap();
    }
    // Simulate a database written before built-ins existed.
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "DROP INDEX prompts_builtin_key;                  ALTER TABLE prompts DROP COLUMN builtin_original;                  ALTER TABLE prompts DROP COLUMN builtin_key;                  DELETE FROM persistence_settings WHERE key = 'schema_fingerprint';",
            )
            .unwrap();
    }
    let database = Persistence::open(&path).unwrap();
    let prompts = database.prompts();
    let old = prompts.list().unwrap();
    assert_eq!(old.len(), 1);
    assert_eq!(old[0].builtin_key, None);
    prompts
        .ensure_builtin(
            "format.strong",
            &draft("Formatting: Strong", &[], "Rewrite."),
            NOW,
        )
        .unwrap();
    assert_eq!(prompts.list().unwrap().len(), 2);
}

#[test]
fn a_renamed_built_in_takes_its_new_name_unless_a_user_prompt_has_it() {
    let (_directory, database) = open_temp();
    let prompts = database.prompts();
    let light = prompts
        .ensure_builtin(
            "format.light",
            &draft("Formatting: Light", &[], "Fix."),
            NOW,
        )
        .unwrap();
    let strong = prompts
        .ensure_builtin(
            "format.strong",
            &draft("Formatting: Strong", &[], "Rewrite."),
            NOW,
        )
        .unwrap();
    let user = prompts
        .create(&draft("Formatting · Strong", &[], "Mine."), NOW)
        .unwrap();

    prompts
        .ensure_builtin(
            "format.light",
            &draft("Formatting · Light", &[], "Fix."),
            NOW + 1,
        )
        .unwrap();
    prompts
        .ensure_builtin(
            "format.strong",
            &draft("Formatting · Strong", &[], "Rewrite."),
            NOW + 1,
        )
        .unwrap();

    // Same prompt, same id and version: references by id keep working.
    let renamed = prompts.get(light).unwrap().unwrap();
    assert_eq!(renamed.name, "Formatting · Light");
    assert_eq!(renamed.version, 1);
    // The user's prompt keeps its name; the built-in keeps its old one.
    assert_eq!(
        prompts.get(strong).unwrap().unwrap().name,
        "Formatting: Strong"
    );
    assert_eq!(
        prompts.get(user).unwrap().unwrap().name,
        "Formatting · Strong"
    );
    assert_eq!(prompts.list().unwrap().len(), 3);
}
