//! Everything the notifier keeps, in one SQLite file in its data folder.

use std::path::Path;
use std::sync::Mutex;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::mail::Mail;
use crate::util::{now, sha256, token};

/// Where approved comments are written into posts.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Writes {
    /// The notifier edits the files in its pages folder.
    #[default]
    Server,
    /// The writing app (the Obsidian plugin) does, from the `approved` feed.
    Obsidian,
}

impl Writes {
    pub fn as_str(self) -> &'static str {
        match self {
            Writes::Server => "server",
            Writes::Obsidian => "obsidian",
        }
    }
}

/// The owner's settings.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Settings {
    /// The site's address, ending in `/`.
    pub site: Option<String>,
    /// The folder the site's pages are served from.
    pub pages: Option<String>,
    pub writes: Writes,
    /// Where notices are emailed.
    pub email: Option<String>,
    pub mail: Mail,
    /// The key writing apps send as `Authorization: Bearer`.
    pub key: String,
    /// `salt$hash`, both hex, Argon2id.
    pub password: Option<String>,
    /// Shown once at the first start, until a password is chosen.
    pub setup_code: Option<String>,
}

/// A notice waiting for the owner's decision (SPEC.md §6).
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Notice {
    pub id: String,
    pub kind: String,
    pub source: String,
    pub target: String,
    pub post: Option<String>,
    pub title: String,
    pub author: String,
    pub words: String,
    pub reaction: Option<String>,
    pub published: Option<String>,
    #[serde(serialize_with = "as_rfc3339")]
    pub received: i64,
    #[serde(skip)]
    pub token: String,
}

fn as_rfc3339<S: serde::Serializer>(seconds: &i64, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&crate::util::rfc3339(*seconds))
}

/// One change to a post's `comments`.
#[derive(Serialize, Clone, Debug)]
pub struct FeedItem {
    pub seq: i64,
    pub action: String,
    pub post: String,
    pub comment: String,
    #[serde(serialize_with = "as_rfc3339")]
    pub at: i64,
}

/// A notice this site sent.
#[derive(Clone, Debug)]
pub struct Sent {
    pub source: String,
    pub target: String,
    pub endpoint: String,
    pub status: String,
    pub at: i64,
}

pub struct Store {
    conn: Mutex<Connection>,
}

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
CREATE TABLE IF NOT EXISTS kv (name TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS incoming (
    id INTEGER PRIMARY KEY, source TEXT NOT NULL, target TEXT NOT NULL,
    received INTEGER NOT NULL, tries INTEGER NOT NULL DEFAULT 0, next_try INTEGER NOT NULL,
    UNIQUE (source, target));
CREATE TABLE IF NOT EXISTS notices (
    id TEXT PRIMARY KEY, kind TEXT NOT NULL, source TEXT NOT NULL, target TEXT NOT NULL, post TEXT,
    title TEXT NOT NULL, author TEXT NOT NULL, words TEXT NOT NULL, reaction TEXT, published TEXT,
    received INTEGER NOT NULL, token TEXT NOT NULL UNIQUE,
    UNIQUE (source, target));
CREATE TABLE IF NOT EXISTS members (post TEXT NOT NULL, comment TEXT NOT NULL, PRIMARY KEY (post, comment));
CREATE TABLE IF NOT EXISTS feed (
    seq INTEGER PRIMARY KEY AUTOINCREMENT, action TEXT NOT NULL, post TEXT NOT NULL,
    comment TEXT NOT NULL, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS denied (hash TEXT PRIMARY KEY, at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (hash TEXT PRIMARY KEY, csrf TEXT NOT NULL, expires INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS pages (path TEXT PRIMARY KEY, hash TEXT NOT NULL, links TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sent (
    id INTEGER PRIMARY KEY, source TEXT NOT NULL, target TEXT NOT NULL, endpoint TEXT NOT NULL,
    status TEXT NOT NULL, at INTEGER NOT NULL);
";

/// How long a session lasts.
const SESSION_SECONDS: i64 = 30 * 24 * 3600;

impl Store {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        let conn = Connection::open(path)?;
        conn.execute_batch(SCHEMA)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> anyhow::Result<T> {
        let conn = self.conn.lock().expect("database mutex poisoned");
        Ok(f(&conn)?)
    }

    pub fn get(&self, name: &str) -> anyhow::Result<Option<String>> {
        self.with(|c| {
            c.query_row("SELECT value FROM kv WHERE name = ?1", [name], |r| r.get(0))
                .optional()
        })
    }

    pub fn set(&self, name: &str, value: &str) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO kv (name, value) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET value = ?2",
                [name, value],
            )
            .map(drop)
        })
    }

    pub fn settings(&self) -> anyhow::Result<Settings> {
        Ok(match self.get("settings")? {
            Some(json) => serde_json::from_str(&json)?,
            None => Settings::default(),
        })
    }

    pub fn save_settings(&self, settings: &Settings) -> anyhow::Result<()> {
        self.set("settings", &serde_json::to_string(settings)?)
    }

    // Incoming notices, checked later (SPEC.md §4.3).

    /// Queues a notice. Returns `false` when the queue is full.
    pub fn enqueue(&self, source: &str, target: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            let queued: i64 = c.query_row("SELECT count(*) FROM incoming", [], |r| r.get(0))?;
            if queued >= 1000 {
                return Ok(false);
            }
            c.execute(
                "INSERT INTO incoming (source, target, received, next_try) VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT (source, target) DO UPDATE SET next_try = min(next_try, ?3), tries = 0",
                params![source, target, now()],
            )?;
            Ok(true)
        })
    }

    pub fn next_incoming(&self) -> anyhow::Result<Option<(i64, String, String, i64)>> {
        self.with(|c| {
            c.query_row(
                "SELECT id, source, target, tries FROM incoming WHERE next_try <= ?1 ORDER BY next_try LIMIT 1",
                [now()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
        })
    }

    pub fn incoming_done(&self, id: i64) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM incoming WHERE id = ?1", [id])
                .map(drop)
        })
    }

    pub fn incoming_retry(&self, id: i64, after: i64) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE incoming SET tries = tries + 1, next_try = ?2 WHERE id = ?1",
                params![id, now() + after],
            )
            .map(drop)
        })
    }

    // Notices waiting for a decision.

    /// Adds a notice, or refreshes the words of one already waiting. Returns the stored notice and
    /// whether it is new.
    pub fn put_notice(&self, mut notice: Notice) -> anyhow::Result<(Notice, bool)> {
        self.with(|c| {
            let existing: Option<(String, String, i64)> = c
                .query_row(
                    "SELECT id, token, received FROM notices WHERE source = ?1 AND target = ?2",
                    [&notice.source, &notice.target],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let fresh = existing.is_none();
            if let Some((id, token, received)) = existing {
                notice.id = id;
                notice.token = token;
                notice.received = received;
            }
            c.execute(
                "INSERT INTO notices (id, kind, source, target, post, title, author, words, reaction, published, received, token)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                 ON CONFLICT (id) DO UPDATE SET kind = ?2, post = ?5, title = ?6, author = ?7, words = ?8,
                     reaction = ?9, published = ?10",
                params![
                    notice.id, notice.kind, notice.source, notice.target, notice.post, notice.title,
                    notice.author, notice.words, notice.reaction, notice.published, notice.received, notice.token
                ],
            )?;
            Ok((notice, fresh))
        })
    }

    fn notice_where(&self, clause: &str, value: &str) -> anyhow::Result<Option<Notice>> {
        let sql = format!(
            "SELECT id, kind, source, target, post, title, author, words, reaction, published, received, token
             FROM notices WHERE {clause} = ?1"
        );
        self.with(|c| c.query_row(&sql, [value], notice_row).optional())
    }

    pub fn notice(&self, id: &str) -> anyhow::Result<Option<Notice>> {
        self.notice_where("id", id)
    }

    pub fn notice_by_token(&self, token: &str) -> anyhow::Result<Option<Notice>> {
        self.notice_where("token", token)
    }

    pub fn notice_for(&self, source: &str, target: &str) -> anyhow::Result<Option<Notice>> {
        self.with(|c| {
            c.query_row(
                "SELECT id, kind, source, target, post, title, author, words, reaction, published, received, token
                 FROM notices WHERE source = ?1 AND target = ?2",
                [source, target],
                notice_row,
            )
            .optional()
        })
    }

    pub fn pending(&self) -> anyhow::Result<Vec<Notice>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT id, kind, source, target, post, title, author, words, reaction, published, received, token
                 FROM notices ORDER BY received DESC, id LIMIT 500",
            )?;
            let rows = stmt.query_map([], notice_row)?;
            rows.collect()
        })
    }

    pub fn delete_notice(&self, id: &str) -> anyhow::Result<bool> {
        self.with(|c| {
            c.execute("DELETE FROM notices WHERE id = ?1", [id])
                .map(|n| n > 0)
        })
    }

    /// Forgets notices nobody decided on within 30 days, and old sessions.
    pub fn sweep(&self) -> anyhow::Result<()> {
        let now = now();
        self.with(|c| {
            c.execute(
                "DELETE FROM notices WHERE received < ?1",
                [now - 30 * 24 * 3600],
            )?;
            c.execute("DELETE FROM sessions WHERE expires < ?1", [now])?;
            c.execute("DELETE FROM sent WHERE at < ?1", [now - 90 * 24 * 3600])?;
            Ok(())
        })
    }

    // Approved comments.

    /// The posts a comment is approved under.
    pub fn posts_of(&self, comment: &str) -> anyhow::Result<Vec<String>> {
        self.with(|c| {
            let mut stmt =
                c.prepare("SELECT post FROM members WHERE comment = ?1 ORDER BY post")?;
            let rows = stmt.query_map([comment], |r| r.get(0))?;
            rows.collect()
        })
    }

    /// Records a change to a post's `comments` and adds it to the feed. Returns `false` when nothing
    /// changed.
    pub fn change_member(&self, post: &str, comment: &str, add: bool) -> anyhow::Result<bool> {
        self.with(|c| {
            let changed = if add {
                c.execute(
                    "INSERT OR IGNORE INTO members (post, comment) VALUES (?1, ?2)",
                    [post, comment],
                )?
            } else {
                c.execute(
                    "DELETE FROM members WHERE post = ?1 AND comment = ?2",
                    [post, comment],
                )?
            };
            if changed > 0 {
                c.execute(
                    "INSERT INTO feed (action, post, comment, at) VALUES (?1, ?2, ?3, ?4)",
                    params![if add { "add" } else { "remove" }, post, comment, now()],
                )?;
            }
            Ok(changed > 0)
        })
    }

    pub fn feed_since(&self, seq: i64) -> anyhow::Result<Vec<FeedItem>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT seq, action, post, comment, at FROM feed WHERE seq > ?1 ORDER BY seq LIMIT 500",
            )?;
            let rows = stmt.query_map([seq], |r| {
                Ok(FeedItem {
                    seq: r.get(0)?,
                    action: r.get(1)?,
                    post: r.get(2)?,
                    comment: r.get(3)?,
                    at: r.get(4)?,
                })
            })?;
            rows.collect()
        })
    }

    // Denied notices: only a hash is kept, so the same page doesn't email again.

    fn denial(source: &str, target: &str) -> String {
        sha256(format!("{source}\n{target}").as_bytes())
    }

    pub fn is_denied(&self, source: &str, target: &str) -> anyhow::Result<bool> {
        let hash = Self::denial(source, target);
        self.with(|c| {
            c.query_row("SELECT 1 FROM denied WHERE hash = ?1", [hash], |_| Ok(()))
                .optional()
                .map(|r| r.is_some())
        })
    }

    pub fn deny(&self, source: &str, target: &str) -> anyhow::Result<()> {
        let hash = Self::denial(source, target);
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO denied (hash, at) VALUES (?1, ?2)",
                params![hash, now()],
            )
            .map(drop)
        })
    }

    // Sessions: the cookie holds a random token; only its hash is kept.

    pub fn new_session(&self) -> anyhow::Result<(String, String)> {
        let (session, csrf) = (token(32), token(16));
        let hash = sha256(session.as_bytes());
        self.with(|c| {
            c.execute(
                "INSERT INTO sessions (hash, csrf, expires) VALUES (?1, ?2, ?3)",
                params![hash, csrf, now() + SESSION_SECONDS],
            )
            .map(drop)
        })?;
        Ok((session, csrf))
    }

    /// The CSRF token of a live session.
    pub fn session(&self, session: &str) -> anyhow::Result<Option<String>> {
        let hash = sha256(session.as_bytes());
        self.with(|c| {
            c.query_row(
                "SELECT csrf FROM sessions WHERE hash = ?1 AND expires >= ?2",
                params![hash, now()],
                |r| r.get(0),
            )
            .optional()
        })
    }

    pub fn end_session(&self, session: &str) -> anyhow::Result<()> {
        let hash = sha256(session.as_bytes());
        self.with(|c| {
            c.execute("DELETE FROM sessions WHERE hash = ?1", [hash])
                .map(drop)
        })
    }

    pub fn end_all_sessions(&self) -> anyhow::Result<()> {
        self.with(|c| c.execute("DELETE FROM sessions", []).map(drop))
    }

    // Pages of this site and what each linked when last sent.

    pub fn page(&self, path: &str) -> anyhow::Result<Option<(String, Vec<String>)>> {
        self.with(|c| {
            c.query_row(
                "SELECT hash, links FROM pages WHERE path = ?1",
                [path],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
        })
        .map(|row| {
            row.map(|(hash, links)| (hash, serde_json::from_str(&links).unwrap_or_default()))
        })
    }

    pub fn set_page(&self, path: &str, hash: &str, links: &[String]) -> anyhow::Result<()> {
        let links = serde_json::to_string(links)?;
        self.with(|c| {
            c.execute(
                "INSERT INTO pages (path, hash, links) VALUES (?1, ?2, ?3)
                 ON CONFLICT (path) DO UPDATE SET hash = ?2, links = ?3",
                [path, hash, &links],
            )
            .map(drop)
        })
    }

    pub fn remove_page(&self, path: &str) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM pages WHERE path = ?1", [path])
                .map(drop)
        })
    }

    pub fn page_paths(&self) -> anyhow::Result<Vec<String>> {
        self.with(|c| {
            let mut stmt = c.prepare("SELECT path FROM pages")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            rows.collect()
        })
    }

    pub fn log_sent(
        &self,
        source: &str,
        target: &str,
        endpoint: &str,
        status: &str,
    ) -> anyhow::Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO sent (source, target, endpoint, status, at) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![source, target, endpoint, status, now()],
            )
            .map(drop)
        })
    }

    pub fn recent_sent(&self, limit: i64) -> anyhow::Result<Vec<Sent>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT source, target, endpoint, status, at FROM sent ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([limit], |r| {
                Ok(Sent {
                    source: r.get(0)?,
                    target: r.get(1)?,
                    endpoint: r.get(2)?,
                    status: r.get(3)?,
                    at: r.get(4)?,
                })
            })?;
            rows.collect()
        })
    }
}

fn notice_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Notice> {
    Ok(Notice {
        id: r.get(0)?,
        kind: r.get(1)?,
        source: r.get(2)?,
        target: r.get(3)?,
        post: r.get(4)?,
        title: r.get(5)?,
        author: r.get(6)?,
        words: r.get(7)?,
        reaction: r.get(8)?,
        published: r.get(9)?,
        received: r.get(10)?,
        token: r.get(11)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = Store::open(&dir.path().join("notifier.db")).expect("open");
        (dir, store)
    }

    fn notice(source: &str) -> Notice {
        Notice {
            id: token(8),
            kind: "comment".into(),
            source: source.into(),
            target: "https://ann.example/a.md".into(),
            post: Some("https://ann.example/a.md".into()),
            title: "Re: A".into(),
            author: "Ben".into(),
            words: "Hi".into(),
            reaction: None,
            published: None,
            received: now(),
            token: token(16),
        }
    }

    #[test]
    fn a_notice_seen_again_keeps_its_id_and_token() {
        let (_dir, store) = store();
        let (first, fresh) = store
            .put_notice(notice("https://ben.example/re.md"))
            .expect("put");
        assert!(fresh);
        let mut again = notice("https://ben.example/re.md");
        again.words = "Edited".into();
        let (second, fresh) = store.put_notice(again).expect("put");
        assert!(!fresh);
        assert_eq!(
            (second.id.as_str(), second.token.as_str()),
            (first.id.as_str(), first.token.as_str())
        );
        assert_eq!(
            store.notice(&first.id).expect("get").expect("there").words,
            "Edited"
        );
        assert_eq!(
            store
                .notice_by_token(&first.token)
                .expect("get")
                .expect("there")
                .id,
            first.id
        );
    }

    #[test]
    fn approving_twice_changes_the_feed_once() {
        let (_dir, store) = store();
        assert!(store.change_member("p", "c", true).expect("add"));
        assert!(!store.change_member("p", "c", true).expect("add again"));
        assert!(store.change_member("p", "c", false).expect("remove"));
        let feed = store.feed_since(0).expect("feed");
        assert_eq!(
            feed.iter().map(|f| f.action.as_str()).collect::<Vec<_>>(),
            ["add", "remove"]
        );
        assert_eq!(store.feed_since(feed[0].seq).expect("feed").len(), 1);
    }

    #[test]
    fn sessions_and_denials_keep_only_hashes() {
        let (_dir, store) = store();
        let (session, csrf) = store.new_session().expect("session");
        assert_eq!(
            store.session(&session).expect("get").as_deref(),
            Some(csrf.as_str())
        );
        store.end_session(&session).expect("end");
        assert_eq!(store.session(&session).expect("get"), None);
        store.deny("s", "t").expect("deny");
        assert!(store.is_denied("s", "t").expect("check"));
        assert!(!store.is_denied("s", "u").expect("check"));
    }
}
