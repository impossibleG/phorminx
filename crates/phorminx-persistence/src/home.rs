//! What Home shows besides the lists other pages already own: counts since a
//! moment (this week), the latest investigation captures and incoming
//! messages for the timeline, and which saved action runs most often.
//!
//! Action runs keep only the action's id and when it ran, never what was sent.

use rusqlite::{params, Connection};

use crate::{PersistenceError, Result};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS action_runs (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    action_id    TEXT NOT NULL,
    ran_at_ms    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS action_runs_ran_idx ON action_runs(ran_at_ms DESC);
";

/// Runs older than this are dropped when a new run is recorded.
const KEEP_RUNS_MS: i64 = 400 * 24 * 60 * 60 * 1000;
const MAX_TEXT: usize = 280;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HomeCounts {
    pub dictations: u64,
    pub meetings: u64,
    pub captures: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HomeCapture {
    pub investigation_id: i64,
    pub investigation_title: String,
    pub kind: String,
    /// The card's title, or the start of its text or link when untitled.
    pub label: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HomeIncoming {
    pub contact_id: i64,
    pub contact_name: String,
    pub text: String,
    pub at_ms: i64,
    pub unread: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HomeMeeting {
    pub id: i64,
    pub title: String,
    pub created_at_ms: i64,
    pub ended_at_ms: i64,
    /// The final transcript was made for this meeting.
    pub has_final: bool,
    /// A summary was written for this meeting.
    pub has_summary: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActionUse {
    pub action_id: String,
    pub runs: u64,
    pub last_ran_at_ms: i64,
}

pub struct HomeRepository<'a> {
    connection: &'a Connection,
}

fn clip(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= MAX_TEXT {
        return flat;
    }
    let mut cut: String = flat.chars().take(MAX_TEXT - 1).collect();
    cut.push('…');
    cut
}

fn valid_action_id(id: &str) -> bool {
    (1..=128).contains(&id.len())
}

impl<'a> HomeRepository<'a> {
    pub(crate) fn new(connection: &'a Connection) -> Self {
        Self { connection }
    }

    /// Dictations, saved meetings and investigation captures since `since_ms`.
    pub fn counts_since(&self, since_ms: i64) -> Result<HomeCounts> {
        let count = |sql: &str| -> Result<u64> {
            let value: i64 = self
                .connection
                .query_row(sql, [since_ms], |row| row.get(0))?;
            Ok(value.max(0) as u64)
        };
        Ok(HomeCounts {
            dictations: count("SELECT COUNT(*) FROM dictation_history WHERE created_at_ms >= ?1")?,
            meetings: count(
                "SELECT COUNT(*) FROM meeting_sessions WHERE created_at_ms >= ?1 AND ended_at_ms IS NOT NULL",
            )?,
            captures: count(
                "SELECT COUNT(*) FROM investigation_items WHERE created_at_ms >= ?1 AND kind <> 'answer'",
            )?,
        })
    }

    /// The newest captures since `since_ms`, newest first. Assistant answers
    /// are not captures and are left out.
    pub fn recent_captures(&self, since_ms: i64, limit: usize) -> Result<Vec<HomeCapture>> {
        let mut statement = self.connection.prepare(
            "SELECT i.investigation_id, v.title, i.kind, i.title, i.body, i.link_title, i.url, i.created_at_ms
               FROM investigation_items i JOIN investigations v ON v.id = i.investigation_id
              WHERE i.created_at_ms >= ?1 AND i.kind <> 'answer'
              ORDER BY i.created_at_ms DESC, i.id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![since_ms, limit.min(200) as i64], |row| {
            let title: String = row.get(3)?;
            let body: String = row.get(4)?;
            let link_title: Option<String> = row.get(5)?;
            let url: Option<String> = row.get(6)?;
            let label = [Some(title), link_title, Some(body), url]
                .into_iter()
                .flatten()
                .find(|text| !text.trim().is_empty())
                .unwrap_or_default();
            Ok(HomeCapture {
                investigation_id: row.get(0)?,
                investigation_title: row.get(1)?,
                kind: row.get(2)?,
                label: clip(&label),
                created_at_ms: row.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The newest incoming message from each contact since `since_ms`,
    /// newest first, with whether it is still unread. Blocked contacts are left out.
    pub fn recent_incoming(&self, since_ms: i64, limit: usize) -> Result<Vec<HomeIncoming>> {
        let mut statement = self.connection.prepare(
            "SELECT c.id, COALESCE(NULLIF(c.nickname, ''), c.display_name), m.text,
                    COALESCE(m.received_at_ms, m.sent_at_ms) AS at_ms, m.unread
               FROM messaging_messages m JOIN messaging_contacts c ON c.id = m.contact_id
              WHERE m.direction = 'in' AND c.blocked = 0
                AND COALESCE(m.received_at_ms, m.sent_at_ms) >= ?1
                AND m.id = (SELECT MAX(n.id) FROM messaging_messages n
                             WHERE n.contact_id = m.contact_id AND n.direction = 'in')
              ORDER BY at_ms DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![since_ms, limit.min(100) as i64], |row| {
            Ok(HomeIncoming {
                contact_id: row.get(0)?,
                contact_name: row.get(1)?,
                text: clip(&row.get::<_, String>(2)?),
                at_ms: row.get(3)?,
                unread: row.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Meetings that ended since `since_ms`, newest first.
    pub fn recent_meetings(&self, since_ms: i64, limit: usize) -> Result<Vec<HomeMeeting>> {
        let mut statement = self.connection.prepare(
            "SELECT s.id, s.title, s.created_at_ms, s.ended_at_ms,
                    EXISTS(SELECT 1 FROM meeting_final_segments f WHERE f.session_id = s.id),
                    EXISTS(SELECT 1 FROM meeting_summaries m WHERE m.session_id = s.id)
               FROM meeting_sessions s
              WHERE s.ended_at_ms IS NOT NULL AND s.ended_at_ms >= ?1
              ORDER BY s.ended_at_ms DESC, s.id DESC LIMIT ?2",
        )?;
        let rows = statement.query_map(params![since_ms, limit.min(100) as i64], |row| {
            Ok(HomeMeeting {
                id: row.get(0)?,
                title: clip(&crate::meeting::shown_title(row.get(1)?)),
                created_at_ms: row.get(2)?,
                ended_at_ms: row.get(3)?,
                has_final: row.get(4)?,
                has_summary: row.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Remembers that a saved action ran.
    pub fn record_action_run(&self, action_id: &str, now_ms: i64) -> Result<()> {
        if !valid_action_id(action_id) {
            return Err(PersistenceError::Validation {
                field: "action_id",
                reason: "invalid action id",
            });
        }
        self.connection.execute(
            "INSERT INTO action_runs(action_id, ran_at_ms) VALUES (?1, ?2)",
            params![action_id, now_ms],
        )?;
        self.connection.execute(
            "DELETE FROM action_runs WHERE ran_at_ms < ?1",
            [now_ms.saturating_sub(KEEP_RUNS_MS)],
        )?;
        Ok(())
    }

    /// Actions by how often they ran since `since_ms`, most first; ties go to
    /// the one that ran last.
    pub fn action_use_since(&self, since_ms: i64) -> Result<Vec<ActionUse>> {
        let mut statement = self.connection.prepare(
            "SELECT action_id, COUNT(*), MAX(ran_at_ms) FROM action_runs
              WHERE ran_at_ms >= ?1 GROUP BY action_id
              ORDER BY COUNT(*) DESC, MAX(ran_at_ms) DESC LIMIT 20",
        )?;
        let rows = statement.query_map([since_ms], |row| {
            Ok(ActionUse {
                action_id: row.get(0)?,
                runs: row.get::<_, i64>(1)?.max(0) as u64,
                last_ran_at_ms: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }
}

#[cfg(test)]
mod tests {
    use crate::Persistence;

    fn db() -> (tempfile::TempDir, Persistence) {
        let directory = tempfile::tempdir().unwrap();
        let db = Persistence::open(directory.path().join("phorminx.db")).unwrap();
        (directory, db)
    }

    #[test]
    fn action_use_counts_runs_and_breaks_ties_by_recency() {
        let (_dir, db) = db();
        let home = db.home();
        home.record_action_run("slack", 1_000).unwrap();
        home.record_action_run("mail", 2_000).unwrap();
        home.record_action_run("slack", 3_000).unwrap();
        home.record_action_run("notion", 4_000).unwrap();
        home.record_action_run("mail", 5_000).unwrap();
        let use_ = home.action_use_since(0).unwrap();
        assert_eq!(
            use_.iter()
                .map(|u| (u.action_id.as_str(), u.runs))
                .collect::<Vec<_>>(),
            [("mail", 2), ("slack", 2), ("notion", 1)]
        );
        assert_eq!(home.action_use_since(4_500).unwrap().len(), 1);
        assert!(home.record_action_run("", 6_000).is_err());
    }

    #[test]
    fn old_action_runs_are_pruned() {
        let (_dir, db) = db();
        let home = db.home();
        home.record_action_run("old", 0).unwrap();
        home.record_action_run("new", super::KEEP_RUNS_MS + 10)
            .unwrap();
        let ids: Vec<_> = home
            .action_use_since(0)
            .unwrap()
            .into_iter()
            .map(|u| u.action_id)
            .collect();
        assert_eq!(ids, ["new"]);
    }

    #[test]
    fn counts_and_captures_since_a_moment() {
        let (_dir, db) = db();
        let investigations = db.investigations();
        let id = investigations
            .create("Supplier contract review", 100)
            .unwrap();
        let connection = &db.connection;
        connection.execute("INSERT INTO investigation_items(investigation_id, kind, title, body, created_at_ms, updated_at_ms) VALUES (?1,'note','','Clause 7.2 changes the price',500,500)", [id]).unwrap();
        connection.execute("INSERT INTO investigation_items(investigation_id, kind, title, body, url, created_at_ms, updated_at_ms) VALUES (?1,'link','','', 'https://example.com/index',900,900)", [id]).unwrap();
        connection.execute("INSERT INTO investigation_items(investigation_id, kind, title, body, created_at_ms, updated_at_ms) VALUES (?1,'answer','','not a capture',950,950)", [id]).unwrap();
        connection.execute("INSERT INTO investigation_items(investigation_id, kind, title, body, created_at_ms, updated_at_ms) VALUES (?1,'note','Old','',10,10)", [id]).unwrap();
        connection.execute("INSERT INTO meeting_sessions(title, source, created_at_ms, updated_at_ms, ended_at_ms) VALUES ('Weekly ops','mic',600,700,700)", []).unwrap();
        connection.execute("INSERT INTO meeting_sessions(title, source, created_at_ms, updated_at_ms) VALUES ('Live now','mic',800,800)", []).unwrap();
        let home = db.home();
        let counts = home.counts_since(400).unwrap();
        assert_eq!(
            (counts.dictations, counts.meetings, counts.captures),
            (0, 1, 2)
        );
        let meetings = home.recent_meetings(400, 10).unwrap();
        assert_eq!(meetings.len(), 1, "a meeting still running is not listed");
        assert_eq!(
            (
                meetings[0].title.as_str(),
                meetings[0].ended_at_ms,
                meetings[0].has_final
            ),
            ("Weekly ops", 700, false)
        );
        let captures = home.recent_captures(400, 10).unwrap();
        assert_eq!(captures.len(), 2);
        assert_eq!(captures[0].kind, "link");
        assert_eq!(captures[0].label, "https://example.com/index");
        assert_eq!(captures[1].label, "Clause 7.2 changes the price");
        assert_eq!(captures[1].investigation_title, "Supplier contract review");
    }

    #[test]
    fn newest_incoming_message_per_contact() {
        let (_dir, db) = db();
        let connection = &db.connection;
        connection.execute("INSERT INTO messaging_contacts(identity_key, contacts_address, display_name, nickname, added_at_ms) VALUES (x'01','a','Ana','Ana Ribeiro',1)", []).unwrap();
        connection.execute("INSERT INTO messaging_contacts(identity_key, contacts_address, display_name, blocked, added_at_ms) VALUES (x'02','b','Spam',1,1)", []).unwrap();
        let insert = "INSERT INTO messaging_messages(contact_id, message_uuid, direction, text, sent_at_ms, received_at_ms, state, unread) VALUES (?1,?2,?3,?4,?5,?6,'received',?7)";
        connection
            .execute(
                insert,
                rusqlite::params![1, "u1", "in", "Did they agree?", 100, 110, 0],
            )
            .unwrap();
        connection
            .execute(
                insert,
                rusqlite::params![1, "u2", "out", "Not yet", 120, None::<i64>, 0],
            )
            .unwrap();
        connection
            .execute(
                insert,
                rusqlite::params![1, "u3", "in", "Can you send   the numbers?", 130, 140, 1],
            )
            .unwrap();
        connection
            .execute(
                insert,
                rusqlite::params![2, "u4", "in", "buy now", 150, 150, 1],
            )
            .unwrap();
        let incoming = db.home().recent_incoming(0, 10).unwrap();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].contact_name, "Ana Ribeiro");
        assert_eq!(incoming[0].text, "Can you send the numbers?");
        assert_eq!(incoming[0].at_ms, 140);
        assert!(incoming[0].unread);
        assert!(db.home().recent_incoming(200, 10).unwrap().is_empty());
    }
}
