//! Own state: what was seen, deadlines, files and reply drafts.

use anyhow::Result;
use chrono::{DateTime, Local, TimeZone};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, MutexGuard};

use crate::results::Own;

pub struct Store(Mutex<Connection>);

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS items (
    id INTEGER PRIMARY KEY, conversation TEXT NOT NULL, message TEXT NOT NULL, root TEXT,
    source TEXT NOT NULL, subject TEXT NOT NULL, place TEXT NOT NULL, team_id TEXT,
    sender TEXT NOT NULL, role TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL, files TEXT NOT NULL,
    at INTEGER NOT NULL, edited_at INTEGER NOT NULL, level TEXT NOT NULL, score INTEGER NOT NULL,
    tags TEXT NOT NULL, reasons TEXT NOT NULL, done INTEGER NOT NULL DEFAULT 0, notified INTEGER NOT NULL DEFAULT 0,
    UNIQUE (conversation, message));
CREATE INDEX IF NOT EXISTS items_at ON items (at);
CREATE TABLE IF NOT EXISTS deadlines (
    id INTEGER PRIMARY KEY, subject TEXT NOT NULL, kind TEXT NOT NULL, title TEXT NOT NULL,
    at INTEGER NOT NULL, has_time INTEGER NOT NULL, approximate INTEGER NOT NULL, snippet TEXT NOT NULL,
    source TEXT NOT NULL, reference TEXT NOT NULL, state TEXT NOT NULL DEFAULT 'open',
    reminded INTEGER NOT NULL DEFAULT 1000000, UNIQUE (reference, kind, at));
CREATE TABLE IF NOT EXISTS files (
    id INTEGER PRIMARY KEY, reference TEXT NOT NULL UNIQUE, site TEXT NOT NULL, subject TEXT NOT NULL, path TEXT NOT NULL,
    size INTEGER NOT NULL, modified TEXT NOT NULL, state TEXT NOT NULL, note TEXT NOT NULL DEFAULT '',
    local TEXT, hash TEXT, own INTEGER NOT NULL DEFAULT 0, changed_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS drafts (
    id INTEGER PRIMARY KEY, conversation TEXT NOT NULL, title TEXT NOT NULL, message TEXT NOT NULL,
    reply_to TEXT, sender TEXT NOT NULL, incoming TEXT NOT NULL, text TEXT NOT NULL, note TEXT NOT NULL DEFAULT '',
    needs_you INTEGER NOT NULL, state TEXT NOT NULL, created_at INTEGER NOT NULL, send_at INTEGER,
    sent_at INTEGER, automatic INTEGER NOT NULL DEFAULT 0, UNIQUE (conversation, message));
CREATE TABLE IF NOT EXISTS talk (id INTEGER PRIMARY KEY AUTOINCREMENT, who TEXT NOT NULL, text TEXT NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS findings (
    id INTEGER PRIMARY KEY, item INTEGER, title TEXT NOT NULL, kind TEXT NOT NULL, wanted TEXT NOT NULL, note TEXT NOT NULL,
    source TEXT NOT NULL, at INTEGER NOT NULL, learned INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS rules (
    id INTEGER PRIMARY KEY, pattern TEXT NOT NULL, subject TEXT NOT NULL, sender TEXT NOT NULL, points INTEGER NOT NULL,
    no_deadline INTEGER NOT NULL, reason TEXT NOT NULL, state TEXT NOT NULL, note TEXT NOT NULL DEFAULT '',
    hits INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS calls (
    at INTEGER NOT NULL, purpose TEXT NOT NULL, input INTEGER NOT NULL, cached INTEGER NOT NULL, output INTEGER NOT NULL, cost REAL NOT NULL);
CREATE TABLE IF NOT EXISTS actions (
    id INTEGER PRIMARY KEY, turn INTEGER NOT NULL, kind TEXT NOT NULL, label TEXT NOT NULL, data TEXT NOT NULL,
    state TEXT NOT NULL, note TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS reminders (
    id INTEGER PRIMARY KEY, turn INTEGER NOT NULL, text TEXT NOT NULL, at INTEGER, sender TEXT NOT NULL, place TEXT NOT NULL,
    words TEXT NOT NULL, once INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'open', created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS results (
    id INTEGER PRIMARY KEY, file INTEGER NOT NULL, position INTEGER NOT NULL, sheet TEXT NOT NULL, cells TEXT NOT NULL,
    before TEXT NOT NULL, by_name INTEGER NOT NULL, log TEXT NOT NULL, changed_at INTEGER NOT NULL, told INTEGER NOT NULL,
    UNIQUE (file, position));
CREATE TABLE IF NOT EXISTS modes (conversation TEXT PRIMARY KEY, mode TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS followed (conversation TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS seen_visible (conversation TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS channel_rules (conversation TEXT PRIMARY KEY, follow INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: i64,
    pub conversation: String,
    pub message: String,
    pub root: Option<String>,
    /// "channel" or "chat"
    pub source: String,
    pub subject: String,
    pub place: String,
    pub team_id: Option<String>,
    pub sender: String,
    pub role: String,
    pub title: String,
    pub body: String,
    pub files: serde_json::Value,
    pub at: i64,
    pub edited_at: i64,
    pub level: String,
    pub score: i32,
    pub tags: serde_json::Value,
    pub reasons: serde_json::Value,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Deadline {
    pub id: i64,
    pub subject: String,
    pub kind: String,
    pub title: String,
    pub at: i64,
    pub has_time: bool,
    pub approximate: bool,
    pub snippet: String,
    pub source: String,
    pub reference: String,
    pub state: String,
    pub reminded: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct File {
    pub id: i64,
    pub reference: String,
    pub site: String,
    pub subject: String,
    pub path: String,
    pub size: i64,
    pub modified: String,
    /// saved, updated, have, skipped, failed, waiting
    pub state: String,
    pub note: String,
    pub local: Option<String>,
    pub hash: Option<String>,
    pub own: bool,
    pub changed_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Draft {
    pub id: i64,
    pub conversation: String,
    pub title: String,
    pub message: String,
    pub reply_to: Option<String>,
    pub sender: String,
    pub incoming: String,
    pub text: String,
    pub note: String,
    pub needs_you: bool,
    /// open, sending, sent, in_client, dismissed, answered, failed. Messages from the assistant start
    /// as proposed and can be scheduled, `send_at` is the time the user wants.
    pub state: String,
    pub created_at: i64,
    pub send_at: Option<i64>,
    pub sent_at: Option<i64>,
    pub automatic: bool,
}

/// One side of the talk with the assistant: "me" or "agent".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Turn {
    pub id: i64,
    pub who: String,
    pub text: String,
    pub at: i64,
}

/// A mistake of the rules, found by the daily check or pointed out by the user.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub id: i64,
    pub item: Option<i64>,
    pub title: String,
    /// level, missing_deadline, wrong_deadline
    pub kind: String,
    /// The level the message should have had, if that was the mistake.
    pub wanted: String,
    pub note: String,
    /// "check" or "user"
    pub source: String,
    pub at: i64,
}

/// A learned rule as it is stored. See `classify::Learned`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Rule {
    pub id: i64,
    pub pattern: String,
    pub subject: String,
    pub sender: String,
    pub points: i32,
    pub no_deadline: bool,
    pub reason: String,
    /// on, off (by the user), dropped (by the model), rejected (by the test)
    pub state: String,
    pub note: String,
    /// New messages it has applied to.
    pub hits: i64,
    pub created_at: i64,
}

/// A row about the user in a table of results, or their section of a log. See `results.rs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Found {
    pub id: i64,
    pub file: i64,
    pub subject: String,
    pub path: String,
    pub own: Own,
    /// The cells of the version before, empty when there was none.
    pub before: Vec<(String, String)>,
    pub changed_at: i64,
    /// The notification was shown.
    pub told: bool,
}

/// One use of the model. `input` was read in full, `cached` at a small part of the price.
#[derive(Debug, Clone)]
pub struct Call {
    pub at: i64,
    pub purpose: String,
    pub input: i64,
    pub cached: i64,
    pub output: i64,
    pub cost: f64,
}

/// The use of the model over some time. Cached tokens cost next to nothing and are only in `cost`,
/// which is what the API would charge, in dollars.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Usage {
    pub drafts: i64,
    pub calls: i64,
    pub tokens: i64,
    pub cost: f64,
}

/// Something the assistant did, or wants to do after the user agrees.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Action {
    pub id: i64,
    pub turn: i64,
    /// log, file, or what to do: react, auto, resume
    pub kind: String,
    pub label: String,
    pub data: serde_json::Value,
    /// proposed, working, done, failed, dismissed
    pub state: String,
    pub note: String,
}

/// A notification the user asked for: at a time, or when a message arrives that fits.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Reminder {
    pub id: i64,
    pub turn: i64,
    pub text: String,
    pub at: Option<i64>,
    pub sender: String,
    pub place: String,
    pub words: String,
    pub once: bool,
    /// open, done, cancelled
    pub state: String,
    pub created_at: i64,
}

pub fn now() -> i64 {
    Local::now().timestamp()
}

pub fn local(seconds: i64) -> DateTime<Local> {
    Local.timestamp_opt(seconds, 0).single().unwrap_or_else(Local::now)
}

impl Store {
    pub fn open() -> Result<Store> {
        let folder = crate::config::data_dir();
        crate::config::private_dir(&folder)?;
        Store::from(Connection::open(folder.join("state.sqlite3"))?)
    }

    fn from(db: Connection) -> Result<Store> {
        db.busy_timeout(std::time::Duration::from_secs(5))?;
        db.execute_batch(SCHEMA)?;
        // The version of a message or a file that the daily check has seen, and the version of a file
        // in which the user was looked for.
        for (table, column) in [("items", "checked"), ("files", "checked"), ("files", "looked")] {
            let known = db.query_row("SELECT count(*) FROM pragma_table_info(?1) WHERE name = ?2", [table, column], |r| r.get::<_, i64>(0))?;
            if known == 0 {
                db.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column}"))?;
            }
        }
        Ok(Store(Mutex::new(db)))
    }

    #[cfg(test)]
    pub fn memory() -> Store {
        Store::from(Connection::open_in_memory().unwrap()).unwrap()
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn meta(&self, key: &str) -> Option<String> {
        self.db().query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0)).optional().ok().flatten()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.db().execute("INSERT INTO meta VALUES (?1, ?2) ON CONFLICT (key) DO UPDATE SET value = ?2", [key, value])?;
        Ok(())
    }

    // Followed conversations

    pub fn followed(&self) -> Result<HashSet<String>> {
        self.ids("SELECT conversation FROM followed")
    }

    /// Channels that were once shown in Teams. Hidden now means that the user hid them.
    pub fn seen_visible(&self) -> Result<HashSet<String>> {
        self.ids("SELECT conversation FROM seen_visible")
    }

    fn ids(&self, sql: &str) -> Result<HashSet<String>> {
        let db = self.db();
        let mut query = db.prepare(sql)?;
        let rows = query.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// What the user chose in the window, over what Teams shows.
    pub fn channel_rules(&self) -> Result<HashMap<String, bool>> {
        let db = self.db();
        let mut query = db.prepare("SELECT conversation, follow FROM channel_rules")?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_channel_rule(&self, conversation: &str, follow: bool) -> Result<()> {
        self.db().execute(
            "INSERT INTO channel_rules VALUES (?1, ?2) ON CONFLICT (conversation) DO UPDATE SET follow = ?2",
            params![conversation, follow],
        )?;
        Ok(())
    }

    /// Replaces the followed set. Deadlines of everything else are set aside, and come back when
    /// it is followed again. `sites` are the document sites of hidden teams.
    pub fn set_followed(&self, followed: &[&str], visible: &[&str], hidden_sites: &[String]) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        change.execute("DELETE FROM followed", [])?;
        for id in followed {
            change.execute("INSERT OR IGNORE INTO followed VALUES (?1)", [id])?;
        }
        for id in visible {
            change.execute("INSERT OR IGNORE INTO seen_visible VALUES (?1)", [id])?;
        }
        change.execute("UPDATE deadlines SET state = 'open' WHERE state = 'unfollowed'", [])?;
        change.execute(
            "UPDATE deadlines SET state = 'unfollowed' WHERE state = 'open' AND reference LIKE 'msg:%' AND NOT EXISTS
                (SELECT 1 FROM followed f WHERE substr(reference, 5, length(f.conversation) + 1) = f.conversation || ':')",
            [],
        )?;
        for site in hidden_sites {
            change.execute(
                "UPDATE deadlines SET state = 'unfollowed' WHERE state = 'open' AND substr(reference, 1, length(?1) + 6) = 'file:' || ?1 || '/'",
                [site],
            )?;
        }
        change.commit()?;
        Ok(())
    }

    // Items

    /// The stored edit time of a message, when it was seen before.
    pub fn seen(&self, conversation: &str, message: &str) -> Option<i64> {
        self.db()
            .query_row("SELECT edited_at FROM items WHERE conversation = ?1 AND message = ?2", [conversation, message], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    }

    /// Stores a message. An edit updates it and keeps "done" unless it became more important.
    pub fn save_item(&self, item: &Item, notified: bool) -> Result<i64> {
        Ok(self.db().query_row(
            "INSERT INTO items (conversation, message, root, source, subject, place, team_id, sender, role, title, body, files,
                                at, edited_at, level, score, tags, reasons, notified)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)
             ON CONFLICT (conversation, message) DO UPDATE SET
                done = CASE WHEN ?16 > score THEN 0 ELSE done END,
                title = ?10, body = ?11, files = ?12, edited_at = ?14, level = ?15, score = ?16, tags = ?17, reasons = ?18
             RETURNING id",
            params![
                item.conversation, item.message, item.root, item.source, item.subject, item.place, item.team_id, item.sender,
                item.role, item.title, item.body, item.files.to_string(), item.at, item.edited_at, item.level, item.score,
                item.tags.to_string(), item.reasons.to_string(), notified
            ],
            |r| r.get(0),
        )?)
    }

    pub fn items(&self, since: i64, limit: usize) -> Result<Vec<Item>> {
        self.select_items("WHERE at >= ?1 AND conversation IN (SELECT conversation FROM followed) ORDER BY at DESC LIMIT ?2", params![since, limit as i64])
    }

    pub fn unnotified(&self) -> Result<Vec<Item>> {
        self.select_items("WHERE notified = 0 AND done = 0 AND conversation IN (SELECT conversation FROM followed) ORDER BY score DESC, at DESC", [])
    }

    fn select_items(&self, rest: &str, params: impl rusqlite::Params) -> Result<Vec<Item>> {
        let db = self.db();
        let mut query = db.prepare(&format!(
            "SELECT id, conversation, message, root, source, subject, place, team_id, sender, role, title, body, files, at, edited_at,
                    level, score, tags, reasons, done FROM items {rest}"
        ))?;
        let json = |row: &Row, index| -> rusqlite::Result<serde_json::Value> {
            Ok(serde_json::from_str(&row.get::<_, String>(index)?).unwrap_or_default())
        };
        let rows = query.query_map(params, |r| {
            Ok(Item {
                id: r.get(0)?, conversation: r.get(1)?, message: r.get(2)?, root: r.get(3)?, source: r.get(4)?, subject: r.get(5)?,
                place: r.get(6)?, team_id: r.get(7)?, sender: r.get(8)?, role: r.get(9)?, title: r.get(10)?, body: r.get(11)?,
                files: json(r, 12)?, at: r.get(13)?, edited_at: r.get(14)?, level: r.get(15)?, score: r.get(16)?,
                tags: json(r, 17)?, reasons: json(r, 18)?, done: r.get(19)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn mark_notified(&self, ids: &[i64]) -> Result<()> {
        let db = self.db();
        for id in ids {
            db.execute("UPDATE items SET notified = 1 WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    /// Chat messages from before the user's own last message need no attention any more.
    pub fn close_answered_chats(&self, last_words: &std::collections::HashMap<&str, i64>) -> Result<()> {
        let db = self.db();
        for (conversation, at) in last_words {
            db.execute(
                "UPDATE items SET done = 1, notified = 1 WHERE conversation = ?1 AND at <= ?2 AND source = 'chat' AND done = 0",
                params![conversation, at],
            )?;
        }
        Ok(())
    }

    pub fn set_done(&self, id: i64, done: bool) -> Result<()> {
        self.db().execute("UPDATE items SET done = ?2, notified = 1 WHERE id = ?1", params![id, done])?;
        Ok(())
    }

    // Deadlines

    /// Adds a deadline. Returns false when the same one is known, from this or another source.
    pub fn add_deadline(&self, d: &Deadline) -> Result<bool> {
        let db = self.db();
        // The same subject, kind and day from a post and from its PDF is one deadline.
        let known: Option<(i64, bool)> = db
            .query_row(
                "SELECT id, has_time FROM deadlines WHERE subject = ?1 AND kind = ?2 AND date(at, 'unixepoch', 'localtime') = date(?3, 'unixepoch', 'localtime')",
                params![d.subject, d.kind, d.at],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((id, has_time)) = known {
            if d.has_time && !has_time {
                db.execute("UPDATE OR IGNORE deadlines SET at = ?2, has_time = 1 WHERE id = ?1", params![id, d.at])?;
            }
            return Ok(false);
        }
        let added = db.execute(
            "INSERT OR IGNORE INTO deadlines (subject, kind, title, at, has_time, approximate, snippet, source, reference)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![d.subject, d.kind, d.title, d.at, d.has_time, d.approximate, d.snippet, d.source, d.reference],
        )?;
        Ok(added > 0)
    }

    /// Forgets what an edited message or a new version of a file said before.
    pub fn drop_deadlines(&self, reference: &str) -> Result<()> {
        self.db().execute("DELETE FROM deadlines WHERE reference = ?1 AND state = 'open'", [reference])?;
        Ok(())
    }

    pub fn deadlines(&self, from: i64) -> Result<Vec<Deadline>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT id, subject, kind, title, at, has_time, approximate, snippet, source, reference, state, reminded
             FROM deadlines WHERE at >= ?1 AND state != 'unfollowed' ORDER BY at",
        )?;
        let rows = query.query_map([from], |r| {
            Ok(Deadline {
                id: r.get(0)?, subject: r.get(1)?, kind: r.get(2)?, title: r.get(3)?, at: r.get(4)?, has_time: r.get(5)?,
                approximate: r.get(6)?, snippet: r.get(7)?, source: r.get(8)?, reference: r.get(9)?, state: r.get(10)?, reminded: r.get(11)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_deadline_state(&self, id: i64, state: &str) -> Result<()> {
        self.db().execute("UPDATE deadlines SET state = ?2 WHERE id = ?1", params![id, state])?;
        Ok(())
    }

    pub fn set_reminded(&self, id: i64, hours: i64) -> Result<()> {
        self.db().execute("UPDATE deadlines SET reminded = ?2 WHERE id = ?1", [id, hours])?;
        Ok(())
    }

    // Files

    pub fn file(&self, reference: &str) -> Result<Option<File>> {
        Ok(self.select_files("WHERE reference = ?1", [reference])?.pop())
    }

    pub fn file_by_id(&self, id: i64) -> Result<Option<File>> {
        Ok(self.select_files("WHERE id = ?1", [id])?.pop())
    }

    pub fn files(&self, limit: usize) -> Result<Vec<File>> {
        self.select_files("ORDER BY state = 'skipped', modified DESC LIMIT ?1", [limit as i64])
    }

    fn select_files(&self, rest: &str, params: impl rusqlite::Params) -> Result<Vec<File>> {
        let db = self.db();
        let mut query = db.prepare(&format!(
            "SELECT id, reference, site, subject, path, size, modified, state, note, local, hash, own, changed_at FROM files {rest}"
        ))?;
        let rows = query.query_map(params, |r| {
            Ok(File {
                id: r.get(0)?, reference: r.get(1)?, site: r.get(2)?, subject: r.get(3)?, path: r.get(4)?, size: r.get(5)?,
                modified: r.get(6)?, state: r.get(7)?, note: r.get(8)?, local: r.get(9)?, hash: r.get(10)?, own: r.get(11)?, changed_at: r.get(12)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_file(&self, f: &File) -> Result<()> {
        self.db().execute(
            "INSERT INTO files (reference, site, subject, path, size, modified, state, note, local, hash, own, changed_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT (reference) DO UPDATE SET subject = ?3, size = ?5, modified = ?6, state = ?7, note = ?8, local = ?9, hash = ?10, own = ?11, changed_at = ?12",
            params![f.reference, f.site, f.subject, f.path, f.size, f.modified, f.state, f.note, f.local, f.hash, f.own, f.changed_at],
        )?;
        Ok(())
    }

    // Results

    /// The key (`Me::key`) of the version of a file in which the user was looked for.
    pub fn looked(&self, file: i64) -> Option<String> {
        self.db().query_row("SELECT looked FROM files WHERE id = ?1", [file], |r| r.get(0)).optional().ok().flatten().flatten()
    }

    pub fn set_looked(&self, file: i64, key: &str) -> Result<()> {
        self.db().execute("UPDATE files SET looked = ?2 WHERE id = ?1", params![file, key])?;
        Ok(())
    }

    /// Replaces the rows of a file. A row that stays the same keeps its date; a changed one
    /// remembers what it said before. `quiet` rows are never announced.
    pub fn save_results(&self, file: i64, rows: &[Own], at: i64, quiet: bool) -> Result<()> {
        let mut db = self.db();
        let change = db.transaction()?;
        for (position, own) in rows.iter().enumerate() {
            change.execute(
                "INSERT INTO results (file, position, sheet, cells, before, by_name, log, changed_at, told) VALUES (?1,?2,?3,?4,'[]',?5,?6,?7,?8)
                 ON CONFLICT (file, position) DO UPDATE SET sheet = ?3, by_name = ?5, log = ?6,
                    before = CASE WHEN cells = ?4 THEN before ELSE cells END,
                    changed_at = CASE WHEN cells = ?4 THEN changed_at ELSE ?7 END,
                    told = CASE WHEN cells = ?4 THEN told ELSE ?8 END,
                    cells = ?4",
                params![file, position as i64, own.sheet, serde_json::to_string(&own.cells)?, own.by_name, own.log, at, quiet],
            )?;
        }
        change.execute("DELETE FROM results WHERE file = ?1 AND position >= ?2", [file, rows.len() as i64])?;
        change.commit()?;
        Ok(())
    }

    /// Newest first. `since` leaves out files of earlier semesters.
    pub fn results(&self, since: &str) -> Result<Vec<Found>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT r.id, r.file, f.subject, f.path, r.sheet, r.cells, r.before, r.by_name, r.log, r.changed_at, r.told
             FROM results r JOIN files f ON f.id = r.file WHERE f.modified >= ?1 ORDER BY r.changed_at DESC, f.path, r.position",
        )?;
        let pairs = |text: String| serde_json::from_str(&text).unwrap_or_default();
        let rows = query.query_map([since], |r| {
            Ok(Found {
                id: r.get(0)?, file: r.get(1)?, subject: r.get(2)?, path: r.get(3)?,
                own: Own { sheet: r.get(4)?, cells: pairs(r.get(5)?), by_name: r.get(7)?, log: r.get(8)? },
                before: pairs(r.get(6)?), changed_at: r.get(9)?, told: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Files that list the user. Others are in there too, so no model reads them.
    pub fn files_with_results(&self) -> Result<HashSet<i64>> {
        let db = self.db();
        let mut query = db.prepare("SELECT DISTINCT file FROM results")?;
        let rows = query.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn mark_results_told(&self) -> Result<()> {
        self.db().execute("UPDATE results SET told = 1 WHERE told = 0", [])?;
        Ok(())
    }

    // Replies

    pub fn mode(&self, conversation: &str) -> String {
        self.db()
            .query_row("SELECT mode FROM modes WHERE conversation = ?1", [conversation], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
            .unwrap_or_else(|| "ask".into())
    }

    pub fn set_mode(&self, conversation: &str, mode: &str) -> Result<()> {
        let db = self.db();
        db.execute("INSERT INTO modes VALUES (?1, ?2) ON CONFLICT (conversation) DO UPDATE SET mode = ?2", [conversation, mode])?;
        if mode != "auto" {
            db.execute("UPDATE drafts SET send_at = NULL WHERE conversation = ?1 AND state = 'open'", [conversation])?;
        }
        Ok(())
    }

    pub fn has_draft(&self, conversation: &str, message: &str) -> bool {
        self.db()
            .query_row("SELECT 1 FROM drafts WHERE conversation = ?1 AND message = ?2", [conversation, message], |_| Ok(()))
            .optional()
            .is_ok_and(|row| row.is_some())
    }

    /// Stores a draft. An older open draft of the same conversation is replaced.
    pub fn add_draft(&self, d: &Draft) -> Result<i64> {
        let db = self.db();
        db.execute("UPDATE drafts SET state = 'dismissed', send_at = NULL WHERE conversation = ?1 AND state = 'open'", [&d.conversation])?;
        Ok(db.query_row(
            "INSERT INTO drafts (conversation, title, message, reply_to, sender, incoming, text, note, needs_you, state, created_at, send_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
             ON CONFLICT (conversation, message) DO UPDATE SET text = ?7, note = ?8, needs_you = ?9, state = ?10, send_at = ?12
             RETURNING id",
            params![d.conversation, d.title, d.message, d.reply_to, d.sender, d.incoming, d.text, d.note, d.needs_you, d.state, d.created_at, d.send_at],
            |r| r.get(0),
        )?)
    }

    pub fn drafts(&self, states: &[&str], limit: usize) -> Result<Vec<Draft>> {
        let marks = vec!["?"; states.len()].join(",");
        self.select_drafts(
            &format!("WHERE state IN ({marks}) ORDER BY created_at DESC LIMIT {limit}"),
            rusqlite::params_from_iter(states),
        )
    }

    pub fn draft(&self, id: i64) -> Result<Option<Draft>> {
        Ok(self.select_drafts("WHERE id = ?1", [id])?.pop())
    }

    fn select_drafts(&self, rest: &str, params: impl rusqlite::Params) -> Result<Vec<Draft>> {
        let db = self.db();
        let mut query = db.prepare(&format!(
            "SELECT id, conversation, title, message, reply_to, sender, incoming, text, note, needs_you, state, created_at, send_at,
                    sent_at, automatic FROM drafts {rest}"
        ))?;
        let rows = query.query_map(params, |r| {
            Ok(Draft {
                id: r.get(0)?, conversation: r.get(1)?, title: r.get(2)?, message: r.get(3)?, reply_to: r.get(4)?, sender: r.get(5)?,
                incoming: r.get(6)?, text: r.get(7)?, note: r.get(8)?, needs_you: r.get(9)?, state: r.get(10)?, created_at: r.get(11)?,
                send_at: r.get(12)?, sent_at: r.get(13)?, automatic: r.get(14)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Claims an open draft for sending. Only one caller gets it, so nothing is sent twice.
    pub fn claim_draft(&self, id: i64, text: &str, automatic: bool) -> Result<bool> {
        let changed = self.db().execute(
            "UPDATE drafts SET state = 'sending', text = ?2, automatic = ?3, send_at = NULL WHERE id = ?1 AND state IN ('open', 'failed', 'proposed', 'scheduled')",
            params![id, text, automatic],
        )?;
        Ok(changed == 1)
    }

    pub fn finish_draft(&self, id: i64, state: &str, note: &str) -> Result<()> {
        let sent = matches!(state, "sent" | "in_client").then(now);
        self.db().execute(
            "UPDATE drafts SET state = ?2, note = ?3, sent_at = COALESCE(?4, sent_at), send_at = NULL WHERE id = ?1",
            params![id, state, note, sent],
        )?;
        Ok(())
    }

    /// The user does not want it. One that is on its way stays as it is.
    pub fn dismiss(&self, id: i64) -> Result<()> {
        self.db().execute(
            "UPDATE drafts SET state = 'dismissed', send_at = NULL WHERE id = ?1 AND state IN ('open', 'failed', 'proposed', 'scheduled')",
            [id],
        )?;
        Ok(())
    }

    /// What was going on when the service stopped. Nobody knows whether it went out, so it is not repeated.
    pub fn recover(&self) -> Result<()> {
        self.db().execute_batch(
            "UPDATE drafts SET state = 'failed', note = 'interrupted, look into the chat before you send it again' WHERE state = 'sending';
             UPDATE actions SET state = 'failed', note = 'interrupted' WHERE state = 'working'",
        )?;
        Ok(())
    }

    pub fn cancel_automatic(&self, id: i64) -> Result<()> {
        self.db().execute("UPDATE drafts SET send_at = NULL WHERE id = ?1 AND state = 'open'", [id])?;
        Ok(())
    }

    // Assistant

    // Daily check and learned rules

    /// Messages the daily check has not seen in this version. The user's own decisions are not questioned.
    pub fn unchecked_items(&self, since: i64, limit: usize) -> Result<Vec<Item>> {
        self.select_items(
            "WHERE at >= ?1 AND checked IS NOT edited_at AND (done = 0 OR tags LIKE '%\"filtered\"%')
             AND conversation IN (SELECT conversation FROM followed) ORDER BY at DESC LIMIT ?2",
            params![since, limit as i64],
        )
    }

    pub fn unchecked_files(&self, since: &str, limit: usize) -> Result<Vec<File>> {
        self.select_files("WHERE local IS NOT NULL AND modified >= ?1 AND checked IS NOT modified ORDER BY modified DESC LIMIT ?2", params![since, limit as i64])
    }

    pub fn mark_checked(&self, items: &[i64], files: &[i64]) -> Result<()> {
        let db = self.db();
        for id in items {
            db.execute("UPDATE items SET checked = edited_at WHERE id = ?1", [id])?;
        }
        for id in files {
            db.execute("UPDATE files SET checked = modified WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn item_by_id(&self, id: i64) -> Result<Option<Item>> {
        Ok(self.select_items("WHERE id = ?1", [id])?.pop())
    }

    pub fn item_of(&self, conversation: &str, message: &str) -> Result<Option<Item>> {
        Ok(self.select_items("WHERE conversation = ?1 AND message = ?2", [conversation, message])?.pop())
    }

    /// Gives a message another level than the rules did. It counts as announced, the caller tells the user.
    pub fn set_level(&self, item: &Item, level: &str, reason: &str) -> Result<()> {
        let mut reasons = item.reasons.as_array().cloned().unwrap_or_default();
        reasons.push(reason.into());
        let mut tags = item.tags.as_array().cloned().unwrap_or_default();
        tags.retain(|tag| tag != "filtered");
        self.db().execute(
            "UPDATE items SET level = ?2, tags = ?3, reasons = ?4, notified = 1, done = CASE WHEN ?2 = 'low' THEN done ELSE 0 END WHERE id = ?1",
            params![item.id, level, serde_json::Value::from(tags).to_string(), serde_json::Value::from(reasons).to_string()],
        )?;
        Ok(())
    }

    /// Notes a mistake. A newer word on the same message replaces the older one.
    pub fn add_finding(&self, f: &Finding) -> Result<()> {
        let db = self.db();
        if f.item.is_some() {
            db.execute("DELETE FROM findings WHERE item = ?1 AND (kind = ?2) AND learned = 0", params![f.item, f.kind])?;
        }
        db.execute(
            "INSERT INTO findings (item, title, kind, wanted, note, source, at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
            params![f.item, f.title, f.kind, f.wanted, f.note, f.source, f.at],
        )?;
        Ok(())
    }

    pub fn drop_finding(&self, item: i64, kind: &str) -> Result<()> {
        self.db().execute("DELETE FROM findings WHERE item = ?1 AND kind = ?2 AND learned = 0", params![item, kind])?;
        Ok(())
    }

    /// The newest findings first. `fresh` leaves out those that rules were made from already.
    pub fn findings(&self, fresh: bool, limit: usize) -> Result<Vec<Finding>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT id, item, title, kind, wanted, note, source, at FROM findings WHERE learned = 0 OR NOT ?1 ORDER BY id DESC LIMIT ?2",
        )?;
        let rows = query.query_map(params![fresh, limit as i64], |r| {
            Ok(Finding {
                id: r.get(0)?, item: r.get(1)?, title: r.get(2)?, kind: r.get(3)?, wanted: r.get(4)?, note: r.get(5)?, source: r.get(6)?, at: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn mark_learned(&self, findings: &[Finding]) -> Result<()> {
        let db = self.db();
        for finding in findings {
            db.execute("UPDATE findings SET learned = 1 WHERE id = ?1", [finding.id])?;
        }
        Ok(())
    }

    pub fn add_rule(&self, r: &Rule) -> Result<i64> {
        Ok(self.db().query_row(
            "INSERT INTO rules (pattern, subject, sender, points, no_deadline, reason, state, note, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9) RETURNING id",
            params![r.pattern, r.subject, r.sender, r.points, r.no_deadline, r.reason, r.state, r.note, r.created_at],
            |row| row.get(0),
        )?)
    }

    pub fn rules(&self) -> Result<Vec<Rule>> {
        let db = self.db();
        let mut query = db.prepare(
            "SELECT id, pattern, subject, sender, points, no_deadline, reason, state, note, hits, created_at FROM rules ORDER BY id DESC LIMIT 200",
        )?;
        let rows = query.query_map([], |r| {
            Ok(Rule {
                id: r.get(0)?, pattern: r.get(1)?, subject: r.get(2)?, sender: r.get(3)?, points: r.get(4)?, no_deadline: r.get(5)?,
                reason: r.get(6)?, state: r.get(7)?, note: r.get(8)?, hits: r.get(9)?, created_at: r.get(10)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_rule(&self, id: i64, state: &str, note: &str) -> Result<()> {
        self.db().execute("UPDATE rules SET state = ?2, note = ?3 WHERE id = ?1", params![id, state, note])?;
        Ok(())
    }

    pub fn count_hits(&self, rules: &[i64]) -> Result<()> {
        let db = self.db();
        for id in rules {
            db.execute("UPDATE rules SET hits = hits + 1 WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    pub fn add_call(&self, c: &Call) -> Result<()> {
        self.db().execute("INSERT INTO calls VALUES (?1,?2,?3,?4,?5,?6)", params![c.at, c.purpose, c.input, c.cached, c.output, c.cost])?;
        Ok(())
    }

    pub fn usage_since(&self, since: i64) -> Result<Usage> {
        Ok(self.db().query_row(
            "SELECT count(*) FILTER (WHERE purpose = 'draft'), count(*),
                    COALESCE(sum(input + output), 0), COALESCE(sum(cost), 0.0) FROM calls WHERE at >= ?1",
            [since],
            |r| Ok(Usage { drafts: r.get(0)?, calls: r.get(1)?, tokens: r.get(2)?, cost: r.get(3)? }),
        )?)
    }

    pub fn add_turn(&self, who: &str, text: &str) -> Result<i64> {
        let db = self.db();
        Ok(db.query_row("INSERT INTO talk (who, text, at) VALUES (?1, ?2, ?3) RETURNING id", params![who, text, now()], |r| r.get(0))?)
    }

    /// The newest turns, oldest first.
    pub fn talk(&self, limit: usize) -> Result<Vec<Turn>> {
        let db = self.db();
        let mut query = db.prepare("SELECT id, who, text, at FROM talk ORDER BY id DESC LIMIT ?1")?;
        let rows = query.query_map([limit as i64], |r| Ok(Turn { id: r.get(0)?, who: r.get(1)?, text: r.get(2)?, at: r.get(3)? }))?;
        let mut turns = rows.collect::<Result<Vec<_>, _>>()?;
        turns.reverse();
        Ok(turns)
    }

    /// Clears the talk with everything in it that waits for the user. Reminders and confirmed messages stay.
    pub fn forget_talk(&self) -> Result<()> {
        self.db().execute_batch(
            "BEGIN; DELETE FROM talk; UPDATE actions SET state = 'dismissed' WHERE state = 'proposed';
             UPDATE drafts SET state = 'dismissed' WHERE message LIKE 'talk-%' AND state IN ('proposed', 'failed'); COMMIT",
        )?;
        Ok(())
    }

    /// Stores a message the assistant prepared. Other drafts of the conversation stay.
    pub fn add_proposal(&self, d: &Draft) -> Result<i64> {
        Ok(self.db().query_row(
            "INSERT INTO drafts (conversation, title, message, reply_to, sender, incoming, text, note, needs_you, state, created_at, send_at)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12) RETURNING id",
            params![d.conversation, d.title, d.message, d.reply_to, d.sender, d.incoming, d.text, d.note, d.needs_you, d.state, d.created_at, d.send_at],
            |r| r.get(0),
        )?)
    }

    /// Messages the assistant prepared, whatever became of them.
    pub fn proposals(&self) -> Result<Vec<Draft>> {
        self.select_drafts("WHERE message LIKE 'talk-%' ORDER BY id DESC LIMIT 60", [])
    }

    /// The user confirmed a prepared message for its time. False when that is not possible any more.
    pub fn schedule(&self, id: i64, text: &str) -> Result<bool> {
        let changed = self.db().execute(
            "UPDATE drafts SET state = 'scheduled', text = ?2, note = '' WHERE id = ?1 AND state = 'proposed' AND send_at > ?3",
            params![id, text, now()],
        )?;
        Ok(changed == 1)
    }

    pub fn unschedule(&self, id: i64) -> Result<()> {
        self.db().execute("UPDATE drafts SET state = 'proposed' WHERE id = ?1 AND state = 'scheduled'", [id])?;
        Ok(())
    }

    pub fn add_action(&self, a: &Action) -> Result<()> {
        self.db().execute(
            "INSERT INTO actions (turn, kind, label, data, state, note) VALUES (?1,?2,?3,?4,?5,?6)",
            params![a.turn, a.kind, a.label, a.data.to_string(), a.state, a.note],
        )?;
        Ok(())
    }

    /// The newest actions, oldest first.
    pub fn actions(&self) -> Result<Vec<Action>> {
        let db = self.db();
        let mut query = db.prepare("SELECT id, turn, kind, label, data, state, note FROM actions ORDER BY id DESC LIMIT 200")?;
        let rows = query.query_map([], |r| {
            Ok(Action {
                id: r.get(0)?,
                turn: r.get(1)?,
                kind: r.get(2)?,
                label: r.get(3)?,
                data: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default(),
                state: r.get(5)?,
                note: r.get(6)?,
            })
        })?;
        let mut actions = rows.collect::<Result<Vec<_>, _>>()?;
        actions.reverse();
        Ok(actions)
    }

    /// Takes an action that waits for the user. False when it was taken before.
    pub fn claim_action(&self, id: i64, state: &str) -> Result<bool> {
        Ok(self.db().execute("UPDATE actions SET state = ?2 WHERE id = ?1 AND state = 'proposed'", params![id, state])? == 1)
    }

    pub fn finish_action(&self, id: i64, state: &str, note: &str) -> Result<()> {
        self.db().execute("UPDATE actions SET state = ?2, note = ?3 WHERE id = ?1", params![id, state, note])?;
        Ok(())
    }

    pub fn add_reminder(&self, r: &Reminder) -> Result<i64> {
        Ok(self.db().query_row(
            "INSERT INTO reminders (turn, text, at, sender, place, words, once, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8) RETURNING id",
            params![r.turn, r.text, r.at, r.sender, r.place, r.words, r.once, r.created_at],
            |row| row.get(0),
        )?)
    }

    /// Reminders with a time first, in order.
    pub fn reminders(&self, states: &[&str]) -> Result<Vec<Reminder>> {
        let marks = vec!["?"; states.len()].join(",");
        let db = self.db();
        let mut query = db.prepare(&format!(
            "SELECT id, turn, text, at, sender, place, words, once, state, created_at FROM reminders
             WHERE state IN ({marks}) ORDER BY at IS NULL, at, id LIMIT 200"
        ))?;
        let rows = query.query_map(rusqlite::params_from_iter(states), |r| {
            Ok(Reminder {
                id: r.get(0)?,
                turn: r.get(1)?,
                text: r.get(2)?,
                at: r.get(3)?,
                sender: r.get(4)?,
                place: r.get(5)?,
                words: r.get(6)?,
                once: r.get(7)?,
                state: r.get(8)?,
                created_at: r.get(9)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Closes an open reminder. False when it was closed before.
    pub fn close_reminder(&self, id: i64, state: &str) -> Result<bool> {
        Ok(self.db().execute("UPDATE reminders SET state = ?2 WHERE id = ?1 AND state = 'open'", params![id, state])? == 1)
    }

    pub fn automatic_since(&self, conversation: &str, since: i64) -> Result<i64> {
        Ok(self.db().query_row(
            "SELECT count(*) FROM drafts WHERE conversation = ?1 AND automatic = 1 AND sent_at >= ?2",
            params![conversation, since],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_from_post_and_pdf_is_one() {
        let store = Store::memory();
        let mut deadline = Deadline {
            id: 0, subject: "ALG".into(), kind: "deadline".into(), title: "x".into(), at: 1_797_807_540, has_time: false,
            approximate: false, snippet: String::new(), source: "post".into(), reference: "a".into(), state: String::new(), reminded: 0,
        };
        assert!(store.add_deadline(&deadline).unwrap());
        deadline.reference = "b".into();
        deadline.has_time = true;
        assert!(!store.add_deadline(&deadline).unwrap());
        let all = store.deadlines(0).unwrap();
        assert_eq!((all.len(), all[0].has_time), (1, true));
    }

    #[test]
    fn deadlines_of_hidden_places_are_set_aside_and_return() {
        let store = Store::memory();
        for (kind, reference) in [("deadline", "msg:19:a@x:1"), ("exam", "msg:19:ab@x:1"), ("cancelled", "file:/sites/s1/f.pdf"), ("event", "file:/sites/s10/f.pdf")] {
            let deadline = Deadline {
                id: 0, subject: "S".into(), kind: kind.into(), title: "x".into(), at: 100, has_time: false, approximate: false,
                snippet: String::new(), source: "post".into(), reference: reference.into(), state: String::new(), reminded: 0,
            };
            assert!(store.add_deadline(&deadline).unwrap());
        }
        let kinds = || store.deadlines(0).unwrap().into_iter().map(|d| d.kind).collect::<HashSet<_>>();
        store.set_followed(&["19:a@x"], &[], &["/sites/s1".into()]).unwrap();
        assert_eq!(kinds(), HashSet::from(["deadline".into(), "event".into()]));
        store.set_followed(&["19:a@x", "19:ab@x"], &[], &[]).unwrap();
        assert_eq!(kinds().len(), 4);
    }

    #[test]
    fn a_planned_message_is_confirmed_and_sent_once() {
        let store = Store::memory();
        let draft = |message: &str, send_at| Draft {
            id: 0, conversation: "c".into(), title: "T".into(), message: message.into(), reply_to: None, sender: String::new(),
            incoming: String::new(), text: "a".into(), note: String::new(), needs_you: true, state: "proposed".into(),
            created_at: 1, send_at, sent_at: None, automatic: false,
        };
        let planned = store.add_proposal(&draft("talk-1-0", Some(now() + 600))).unwrap();
        let other = store.add_proposal(&draft("talk-1-1", None)).unwrap();
        assert!(!store.schedule(other, "b").unwrap(), "no time was asked for");
        assert!(store.schedule(planned, "b").unwrap() && !store.schedule(planned, "c").unwrap());
        store.unschedule(planned).unwrap();
        assert!(store.schedule(planned, "d").unwrap());
        assert_eq!(store.drafts(&["scheduled"], 9).unwrap()[0].text, "d");
        assert!(store.claim_draft(planned, "d", false).unwrap() && !store.claim_draft(planned, "d", false).unwrap());
        assert_eq!(store.proposals().unwrap().len(), 2);
    }

    #[test]
    fn calls_are_counted() {
        let store = Store::memory();
        for (at, purpose) in [(10, "draft"), (20, "assistant"), (30, "assistant")] {
            store.add_call(&Call { at, purpose: purpose.into(), input: 100, cached: 10, output: 1, cost: 0.5 }).unwrap();
        }
        let usage = store.usage_since(20).unwrap();
        assert_eq!((usage.drafts, usage.calls, usage.tokens, usage.cost), (0, 2, 202, 1.0));
        assert_eq!(store.usage_since(99).unwrap().tokens, 0);
    }

    #[test]
    fn a_reminder_fires_once() {
        let store = Store::memory();
        let id = store.add_reminder(&Reminder { text: "x".into(), at: Some(5), ..Default::default() }).unwrap();
        store.add_reminder(&Reminder { text: "watch".into(), words: "test".into(), ..Default::default() }).unwrap();
        assert_eq!(store.reminders(&["open"]).unwrap().iter().map(|r| r.text.as_str()).collect::<Vec<_>>(), ["x", "watch"]);
        assert!(store.close_reminder(id, "done").unwrap() && !store.close_reminder(id, "done").unwrap());
        assert_eq!(store.reminders(&["open"]).unwrap().len(), 1);
    }

    #[test]
    fn a_draft_is_claimed_once() {
        let store = Store::memory();
        let draft = Draft {
            id: 0, conversation: "c".into(), title: "t".into(), message: "m".into(), reply_to: None, sender: "s".into(),
            incoming: "i".into(), text: "x".into(), note: String::new(), needs_you: false, state: "open".into(), created_at: 1,
            send_at: Some(5), sent_at: None, automatic: false,
        };
        let id = store.add_draft(&draft).unwrap();
        assert!(store.claim_draft(id, "x", false).unwrap());
        assert!(!store.claim_draft(id, "x", false).unwrap());
    }
}
