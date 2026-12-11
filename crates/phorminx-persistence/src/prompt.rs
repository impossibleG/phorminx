//! Named, reusable instruction prompts with a version for every save.
//!
//! Instruction fields elsewhere refer to a prompt by id. They always use the
//! latest version, and a deleted prompt leaves its id unresolved so callers
//! can show it as missing instead of silently dropping text.
//!
//! Built-in prompts (the texts Phorminx ships with) live here too, marked by
//! a `builtin_key`. `builtin_original` keeps the text Phorminx last shipped,
//! so an update can refresh a prompt the user never edited, and "Reset to
//! original" can bring it back. Built-ins keep their name and cannot be
//! deleted.

use rusqlite::{Connection, OptionalExtension, params};

use crate::{PersistenceError, Result};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS prompts (
    id             INTEGER PRIMARY KEY,
    name           TEXT NOT NULL COLLATE NOCASE UNIQUE,
    tags_json      TEXT NOT NULL DEFAULT '[]',
    created_at_ms  INTEGER NOT NULL,
    updated_at_ms  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS prompt_versions (
    prompt_id      INTEGER NOT NULL REFERENCES prompts(id) ON DELETE CASCADE,
    version        INTEGER NOT NULL,
    name           TEXT NOT NULL,
    body           TEXT NOT NULL,
    created_at_ms  INTEGER NOT NULL,
    PRIMARY KEY (prompt_id, version)
);
";

/// Columns added after the first release of the library: `(name, statement)`.
pub(crate) const ADDITIVE_COLUMNS: [(&str, &str); 2] = [
    (
        "builtin_key",
        "ALTER TABLE prompts ADD COLUMN builtin_key TEXT",
    ),
    (
        "builtin_original",
        "ALTER TABLE prompts ADD COLUMN builtin_original TEXT",
    ),
];
pub(crate) const BUILTIN_INDEX: &str = "CREATE UNIQUE INDEX IF NOT EXISTS prompts_builtin_key \
     ON prompts(builtin_key) WHERE builtin_key IS NOT NULL;";

pub const MAX_PROMPT_NAME_CHARS: usize = 80;
/// Large enough for a meeting plan's instructions, which became prompts.
pub const MAX_PROMPT_BODY_CHARS: usize = 32_000;
pub const MAX_PROMPT_TAGS: usize = 12;
pub const MAX_PROMPT_TAG_CHARS: usize = 32;

/// What a caller saves: a new prompt, or the next version of an existing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptDraft {
    pub name: String,
    pub tags: Vec<String>,
    pub body: String,
}

/// A prompt at its latest version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prompt {
    pub id: i64,
    pub name: String,
    pub tags: Vec<String>,
    pub body: String,
    pub version: i64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    /// Set for a prompt Phorminx ships with.
    pub builtin_key: Option<String>,
    /// The text Phorminx last shipped for a built-in prompt.
    pub builtin_original: Option<String>,
}

impl Prompt {
    /// A built-in prompt whose current text differs from the shipped one.
    pub fn builtin_edited(&self) -> bool {
        self.builtin_original
            .as_deref()
            .is_some_and(|original| original != self.body)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptVersion {
    pub version: i64,
    pub name: String,
    pub body: String,
    pub created_at_ms: i64,
}

pub struct PromptRepository<'connection> {
    connection: &'connection Connection,
}

impl<'connection> PromptRepository<'connection> {
    pub(crate) fn new(connection: &'connection Connection) -> Self {
        Self { connection }
    }

    /// Creates a prompt with its first version.
    pub fn create(&self, draft: &PromptDraft, now_ms: i64) -> Result<i64> {
        let draft = normalized(draft)?;
        let transaction = self.connection.unchecked_transaction()?;
        transaction
            .execute(
                "INSERT INTO prompts(name, tags_json, created_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?3)",
                params![draft.name, serde_json::to_string(&draft.tags)?, now_ms],
            )
            .map_err(duplicate_name)?;
        let id = transaction.last_insert_rowid();
        insert_version(&transaction, id, 1, &draft, now_ms)?;
        transaction.commit()?;
        Ok(id)
    }

    /// Saves a new version. Returns false when the prompt no longer exists.
    pub fn save(&self, id: i64, draft: &PromptDraft, now_ms: i64) -> Result<bool> {
        let draft = normalized(draft)?;
        if let Some(current) = self.get(id)?
            && current.builtin_key.is_some()
            && current.name.to_lowercase() != draft.name.to_lowercase()
        {
            return Err(PersistenceError::Validation {
                field: "prompt_name",
                reason: "a built-in prompt keeps its name",
            });
        }
        let transaction = self.connection.unchecked_transaction()?;
        let updated = transaction
            .execute(
                "UPDATE prompts SET name = ?2, tags_json = ?3, updated_at_ms = ?4 WHERE id = ?1",
                params![id, draft.name, serde_json::to_string(&draft.tags)?, now_ms],
            )
            .map_err(duplicate_name)?;
        if updated == 0 {
            return Ok(false);
        }
        let next: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(version), 0) + 1 FROM prompt_versions WHERE prompt_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        insert_version(&transaction, id, next, &draft, now_ms)?;
        transaction.commit()?;
        Ok(true)
    }

    /// Makes an older version current again by saving it as the newest one,
    /// so the history itself is never rewritten.
    pub fn restore(&self, id: i64, version: i64, now_ms: i64) -> Result<bool> {
        let Some(old) = self
            .versions(id)?
            .into_iter()
            .find(|candidate| candidate.version == version)
        else {
            return Ok(false);
        };
        let Some(current) = self.get(id)? else {
            return Ok(false);
        };
        self.save(
            id,
            &PromptDraft {
                name: old.name,
                tags: current.tags,
                body: old.body,
            },
            now_ms,
        )
    }

    pub fn delete(&self, id: i64) -> Result<bool> {
        if self
            .get(id)?
            .is_some_and(|prompt| prompt.builtin_key.is_some())
        {
            return Err(PersistenceError::Validation {
                field: "prompt",
                reason: "built-in prompts cannot be deleted",
            });
        }
        Ok(self
            .connection
            .execute("DELETE FROM prompts WHERE id = ?1", [id])?
            > 0)
    }

    pub fn get(&self, id: i64) -> Result<Option<Prompt>> {
        Ok(self
            .connection
            .query_row(
                &format!("{SELECT_LATEST} WHERE p.id = ?1"),
                [id],
                prompt_row,
            )
            .optional()?)
    }

    /// The built-in prompt stored under `key`, at its latest version.
    pub fn builtin(&self, key: &str) -> Result<Option<Prompt>> {
        Ok(self
            .connection
            .query_row(
                &format!("{SELECT_LATEST} WHERE p.builtin_key = ?1"),
                [key],
                prompt_row,
            )
            .optional()?)
    }

    /// Adds the built-in prompt `key` if it is missing. When the shipped
    /// text changed and the user never edited the prompt, saves the new text
    /// as its next version; an edited prompt keeps the user's text. Returns
    /// the prompt's id.
    pub fn ensure_builtin(&self, key: &str, draft: &PromptDraft, now_ms: i64) -> Result<i64> {
        let draft = normalized(draft)?;
        if let Some(mut current) = self.builtin(key)? {
            // A built-in renamed in a later release takes its new name, found
            // by its key so references by id keep working, unless another
            // prompt already has that name.
            if current.name != draft.name {
                let renamed = self.connection.execute(
                    "UPDATE prompts SET name = ?2 WHERE id = ?1                      AND NOT EXISTS (SELECT 1 FROM prompts WHERE name = ?2 AND id <> ?1)",
                    params![current.id, draft.name],
                )?;
                if renamed == 1 {
                    current.name = draft.name.clone();
                }
            }
            if current.builtin_original.as_deref() != Some(draft.body.as_str()) {
                if current.builtin_original.as_deref() == Some(current.body.as_str()) {
                    self.save(
                        current.id,
                        &PromptDraft {
                            name: current.name.clone(),
                            tags: current.tags.clone(),
                            body: draft.body.clone(),
                        },
                        now_ms,
                    )?;
                }
                self.connection.execute(
                    "UPDATE prompts SET builtin_original = ?2 WHERE id = ?1",
                    params![current.id, draft.body],
                )?;
            }
            return Ok(current.id);
        }
        // A user prompt may already have the name; the built-in then gets a
        // marked one instead of taking the user's.
        let mut attempt = 0;
        loop {
            let name = match attempt {
                0 => draft.name.clone(),
                1 => format!("{} (built-in)", draft.name),
                n => format!("{} (built-in {n})", draft.name),
            };
            let candidate = PromptDraft {
                name,
                ..draft.clone()
            };
            match self.create(&candidate, now_ms) {
                Ok(id) => {
                    self.connection.execute(
                        "UPDATE prompts SET builtin_key = ?2, builtin_original = ?3 WHERE id = ?1",
                        params![id, key, draft.body],
                    )?;
                    return Ok(id);
                }
                Err(PersistenceError::Validation {
                    field: "prompt_name",
                    ..
                }) if attempt < 20 => attempt += 1,
                Err(error) => return Err(error),
            }
        }
    }

    /// Saves a built-in prompt's shipped text as its newest version. Returns
    /// false for a prompt that does not exist or is not built in.
    pub fn reset_builtin(&self, id: i64, now_ms: i64) -> Result<bool> {
        let Some(current) = self.get(id)? else {
            return Ok(false);
        };
        let Some(original) = current.builtin_original.clone() else {
            return Ok(false);
        };
        self.save(
            id,
            &PromptDraft {
                name: current.name,
                tags: current.tags,
                body: original,
            },
            now_ms,
        )
    }

    /// Every prompt at its latest version, by name.
    pub fn list(&self) -> Result<Vec<Prompt>> {
        let mut statement = self
            .connection
            .prepare(&format!("{SELECT_LATEST} ORDER BY p.name COLLATE NOCASE"))?;
        let rows = statement.query_map([], prompt_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Newest first.
    pub fn versions(&self, id: i64) -> Result<Vec<PromptVersion>> {
        let mut statement = self.connection.prepare(
            "SELECT version, name, body, created_at_ms FROM prompt_versions \
             WHERE prompt_id = ?1 ORDER BY version DESC",
        )?;
        let rows = statement.query_map([id], |row| {
            Ok(PromptVersion {
                version: row.get(0)?,
                name: row.get(1)?,
                body: row.get(2)?,
                created_at_ms: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

const SELECT_LATEST: &str = "SELECT p.id, p.name, p.tags_json, v.body, v.version, \
     p.created_at_ms, p.updated_at_ms, p.builtin_key, p.builtin_original FROM prompts p \
     JOIN prompt_versions v ON v.prompt_id = p.id \
     AND v.version = (SELECT MAX(version) FROM prompt_versions WHERE prompt_id = p.id)";

fn prompt_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Prompt> {
    let tags_json: String = row.get(2)?;
    Ok(Prompt {
        id: row.get(0)?,
        name: row.get(1)?,
        tags: serde_json::from_str(&tags_json).unwrap_or_default(),
        body: row.get(3)?,
        version: row.get(4)?,
        created_at_ms: row.get(5)?,
        updated_at_ms: row.get(6)?,
        builtin_key: row.get(7)?,
        builtin_original: row.get(8)?,
    })
}

fn insert_version(
    connection: &Connection,
    id: i64,
    version: i64,
    draft: &PromptDraft,
    now_ms: i64,
) -> Result<()> {
    connection.execute(
        "INSERT INTO prompt_versions(prompt_id, version, name, body, created_at_ms) \
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, version, draft.name, draft.body, now_ms],
    )?;
    Ok(())
}

fn duplicate_name(error: rusqlite::Error) -> PersistenceError {
    match &error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            PersistenceError::Validation {
                field: "prompt_name",
                reason: "another prompt already has this name",
            }
        }
        _ => PersistenceError::Database(error),
    }
}

fn normalized(draft: &PromptDraft) -> Result<PromptDraft> {
    let name = draft.name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err(PersistenceError::Validation {
            field: "prompt_name",
            reason: "a prompt needs a name",
        });
    }
    if name.chars().count() > MAX_PROMPT_NAME_CHARS {
        return Err(PersistenceError::Validation {
            field: "prompt_name",
            reason: "the name is too long",
        });
    }
    // Instruction fields refer to prompts as `@[Name]`.
    if name.contains(['[', ']']) {
        return Err(PersistenceError::Validation {
            field: "prompt_name",
            reason: "a prompt name cannot contain [ or ]",
        });
    }
    if draft.body.trim().is_empty() {
        return Err(PersistenceError::Validation {
            field: "prompt_body",
            reason: "a prompt needs instructions",
        });
    }
    if draft.body.chars().count() > MAX_PROMPT_BODY_CHARS {
        return Err(PersistenceError::Validation {
            field: "prompt_body",
            reason: "the instructions are too long",
        });
    }
    let mut tags = Vec::new();
    for tag in &draft.tags {
        let tag = tag.trim().trim_start_matches('#').to_lowercase();
        if tag.is_empty() || tags.contains(&tag) {
            continue;
        }
        if tag.chars().count() > MAX_PROMPT_TAG_CHARS {
            return Err(PersistenceError::Validation {
                field: "prompt_tags",
                reason: "a tag is too long",
            });
        }
        tags.push(tag);
    }
    if tags.len() > MAX_PROMPT_TAGS {
        return Err(PersistenceError::Validation {
            field: "prompt_tags",
            reason: "too many tags",
        });
    }
    Ok(PromptDraft {
        name,
        tags,
        body: draft.body.trim().to_owned(),
    })
}
