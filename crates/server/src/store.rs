//! SQLite storage.
//!
//! The tree, accounts and the relation indexes live in ordinary tables. Page
//! content is a CRDT document stored as a snapshot plus the updates received
//! since; `pages.markdown`, `links` and the `board_*` tables are derived from
//! it on every change so that search, relations and MCP never open a document.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use clown_core::links::{LinkTarget, ParsedLink, normalize_title};
use clown_core::search::{Candidate, Query, Search};
use clown_core::tasks::Task;
use clown_core::tree::{MIN_GAP, POSITION_STEP, position_between};
use clown_core::*;
use rusqlite::{Connection, OptionalExtension, Row, params};
use sha2::{Digest, Sha256};

use crate::error::{AppError, AppResult};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS users (
    id TEXT PRIMARY KEY,
    username TEXT NOT NULL UNIQUE COLLATE NOCASE,
    display_name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    is_admin INTEGER NOT NULL DEFAULT 0,
    disabled INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL
);
-- Sign-ins with GitHub that are under way, see `github.rs`. `state` is the
-- random key: the OAuth state while the person is at GitHub, then a
-- one-time ticket. `poll` is the SHA-256 of a desktop app's poll secret.
CREATE TABLE IF NOT EXISTS oauth_states (
    state TEXT PRIMARY KEY,
    purpose TEXT NOT NULL,
    user_id TEXT,
    return_to TEXT,
    poll TEXT,
    note TEXT,
    expires_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS tokens (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    hash TEXT NOT NULL UNIQUE,
    kind TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    last_used_at INTEGER,
    expires_at INTEGER,
    orgs TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS orgs (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS org_members (
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    role TEXT NOT NULL DEFAULT 'member',
    PRIMARY KEY (org_id, user_id)
);
CREATE TABLE IF NOT EXISTS pages (
    id TEXT PRIMARY KEY,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    parent_id TEXT REFERENCES pages(id) ON DELETE CASCADE,
    position REAL NOT NULL,
    title TEXT NOT NULL,
    title_key TEXT NOT NULL,
    icon TEXT,
    markdown TEXT NOT NULL DEFAULT '',
    relations_sig TEXT NOT NULL DEFAULT '',
    created_by TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    deleted_at INTEGER
);
CREATE INDEX IF NOT EXISTS pages_tree ON pages(org_id, parent_id, position);
CREATE INDEX IF NOT EXISTS pages_title ON pages(org_id, title_key);
CREATE TABLE IF NOT EXISTS page_docs (
    page_id TEXT PRIMARY KEY REFERENCES pages(id) ON DELETE CASCADE,
    snapshot BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS page_updates (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    data BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS page_updates_page ON page_updates(page_id, seq);
-- A link written in a note body. `target` is a page id when `by_id` is set,
-- otherwise a normalized title that is resolved when relations are read, so
-- creating, renaming or deleting the target never leaves this table stale.
CREATE TABLE IF NOT EXISTS links (
    src TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    by_id INTEGER NOT NULL,
    target TEXT NOT NULL,
    raw TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS links_src ON links(src);
CREATE INDEX IF NOT EXISTS links_target ON links(target);
CREATE TABLE IF NOT EXISTS board_nodes (
    board_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    page_id TEXT,
    text TEXT NOT NULL,
    PRIMARY KEY (board_id, node_id)
);
CREATE INDEX IF NOT EXISTS board_nodes_page ON board_nodes(page_id);
CREATE TABLE IF NOT EXISTS board_edges (
    board_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    edge_id TEXT NOT NULL,
    from_node TEXT NOT NULL,
    to_node TEXT NOT NULL,
    label TEXT NOT NULL,
    PRIMARY KEY (board_id, edge_id)
);
-- A public read-only link to a page and everything below it. The token is
-- kept readable because the page's members need to see the link again.
CREATE TABLE IF NOT EXISTS shares (
    token TEXT PRIMARY KEY,
    page_id TEXT NOT NULL UNIQUE REFERENCES pages(id) ON DELETE CASCADE,
    created_by TEXT,
    created_at INTEGER NOT NULL
);
-- A whole organization published read-only as documentation: one link per
-- organization, covering every live page, new ones included.
CREATE TABLE IF NOT EXISTS org_shares (
    org_id TEXT PRIMARY KEY REFERENCES orgs(id) ON DELETE CASCADE,
    token TEXT NOT NULL UNIQUE,
    created_by TEXT,
    created_at INTEGER NOT NULL
);
-- Uploaded files. The bytes live on disk, named by their SHA-256, so the
-- same file uploaded twice is stored once.
CREATE TABLE IF NOT EXISTS blobs (
    id TEXT PRIMARY KEY,
    org_id TEXT NOT NULL REFERENCES orgs(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    mime TEXT NOT NULL,
    size INTEGER NOT NULL,
    sha256 TEXT NOT NULL,
    created_by TEXT,
    created_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS blobs_org ON blobs(org_id, created_at);
CREATE INDEX IF NOT EXISTS blobs_sha ON blobs(sha256);
-- Earlier states of a page, for rolling back. Each holds the whole note and
-- whiteboard as they were, so it stays readable whatever happens later.
CREATE TABLE IF NOT EXISTS page_versions (
    id TEXT PRIMARY KEY,
    page_id TEXT NOT NULL REFERENCES pages(id) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    saved_at INTEGER NOT NULL,
    markdown TEXT NOT NULL,
    board TEXT NOT NULL,
    editors TEXT NOT NULL DEFAULT '',
    reason TEXT NOT NULL DEFAULT 'edit'
);
CREATE INDEX IF NOT EXISTS page_versions_page ON page_versions(page_id, saved_at);
";

const PAGE_COLS: &str = "id, org_id, parent_id, position, title, icon, created_at, updated_at, whiteboard";
const USER_COLS: &str = "id, username, display_name, is_admin, disabled, github_login";

/// Unfinished GitHub sign-ins kept at most; more are refused, so the
/// unauthenticated start address cannot grow the table without bound.
const MAX_OAUTH_STATES: i64 = 10_000;

/// Sessions created by signing in last this long.
const SESSION_TTL_MS: i64 = 90 * 24 * 3600 * 1000;

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

fn random_bytes<const N: usize>() -> [u8; N] {
    let mut buf = [0u8; N];
    getrandom::fill(&mut buf).expect("the operating system provides randomness");
    buf
}

/// A 16-character lowercase id carrying 80 random bits.
pub fn new_id() -> Id {
    const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz234567";
    let bytes: [u8; 10] = random_bytes();
    let mut bits = 0u32;
    let mut acc = 0u32;
    let mut out = String::with_capacity(16);
    for byte in bytes {
        acc = acc << 8 | byte as u32;
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[(acc >> bits) as usize & 31] as char);
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn token_hash(token: &str) -> String {
    hex(Sha256::digest(token.as_bytes()).as_slice())
}

fn user_from(row: &Row<'_>) -> rusqlite::Result<User> {
    Ok(User {
        id: row.get(0)?,
        username: row.get(1)?,
        display_name: row.get(2)?,
        is_admin: row.get(3)?,
        disabled: row.get(4)?,
        github_login: row.get(5)?,
        key_orgs: None,
    })
}

fn page_from(row: &Row<'_>) -> rusqlite::Result<PageMeta> {
    Ok(PageMeta {
        id: row.get(0)?,
        org_id: row.get(1)?,
        parent_id: row.get(2)?,
        position: row.get(3)?,
        title: row.get(4)?,
        icon: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        whiteboard: row.get::<_, i64>(8)? != 0,
    })
}

fn blob_from(row: &Row<'_>) -> rusqlite::Result<BlobInfo> {
    Ok(BlobInfo {
        id: row.get(0)?,
        org_id: row.get(1)?,
        name: row.get(2)?,
        mime: row.get(3)?,
        size: row.get(4)?,
        created_at: row.get(5)?,
        created_by: row.get(6)?,
        used_in: Vec::new(),
        in_trash: Vec::new(),
    })
}

/// Saved versions kept per page; older ones are dropped.
const MAX_VERSIONS: i64 = 300;

/// What changed in what is derived from a page's document.
#[derive(Debug)]
pub struct Derived {
    /// Links or whiteboard connections.
    pub relations: bool,
    /// The page's tasks as they are now, when they changed, each with the
    /// card it is on.
    pub tasks: Option<Vec<(Option<Id>, Task)>>,
}

pub struct Store {
    conn: Mutex<Connection>,
}

/// What a public link covers, see [`Store::share_scope`].
pub enum ShareScope {
    Page(PageMeta),
    Org(Org),
}

/// One step of a GitHub sign-in, see the `oauth_states` table.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OAuthState {
    pub key: String,
    /// `login` or `link` while at GitHub; then `pending` (a desktop sign-in
    /// being checked), `ticket` (a browser sign-in to hand over),
    /// `signed_in` or `refused` (a desktop sign-in's outcome).
    pub purpose: String,
    pub user_id: Option<Id>,
    pub return_to: Option<String>,
    pub poll: Option<String>,
    /// Why a sign-in was refused.
    pub note: Option<String>,
}

fn oauth_state_from(row: &Row<'_>) -> rusqlite::Result<OAuthState> {
    Ok(OAuthState {
        key: row.get(0)?,
        purpose: row.get(1)?,
        user_id: row.get(2)?,
        return_to: row.get(3)?,
        poll: row.get(4)?,
        note: row.get(5)?,
    })
}

/// What a signed-in request is acting as.
pub struct Session {
    /// With `key_orgs` set when an API token limited to some organizations
    /// signed the request in.
    pub user: User,
    pub token_id: Id,
    /// Signed in with a personal API token (an agent), not by signing in.
    pub is_key: bool,
}

/// Whether the API token behind `user`, if it is limited, reaches `org_id`.
fn within_key(user: &User, org_id: &str) -> bool {
    user.key_orgs.as_ref().is_none_or(|orgs| orgs.iter().any(|id| id == org_id))
}

fn join_ids(ids: &[Id]) -> String {
    ids.join(",")
}

fn split_ids(text: &str) -> Vec<Id> {
    text.split(',').filter(|id| !id.is_empty()).map(str::to_owned).collect()
}

impl Store {
    pub fn open(path: &Path) -> AppResult<Self> {
        Self::init(Connection::open(path)?)
    }

    #[cfg(test)]
    pub fn in_memory() -> AppResult<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(mut conn: Connection) -> AppResult<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute_batch(crate::comments::SCHEMA)?;
        conn.execute_batch(crate::inbox::SCHEMA)?;
        // Columns added after the first release.
        let has_whiteboard: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('pages') WHERE name = 'whiteboard'")?
            .exists([])?;
        if !has_whiteboard {
            conn.execute_batch("ALTER TABLE pages ADD COLUMN whiteboard INTEGER NOT NULL DEFAULT 0")?;
        }
        let has_github: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('users') WHERE name = 'github_id'")?
            .exists([])?;
        if !has_github {
            // SQLite cannot add a UNIQUE column; the unique index does the same.
            conn.execute_batch(
                "ALTER TABLE users ADD COLUMN github_id INTEGER;
                 ALTER TABLE users ADD COLUMN github_login TEXT;
                 CREATE UNIQUE INDEX users_github ON users(github_id);",
            )?;
        }
        // The organizations an API token is limited to, comma-separated;
        // empty (as for every token made before): all of its owner's.
        let has_token_orgs: bool =
            conn.prepare("SELECT 1 FROM pragma_table_info('tokens') WHERE name = 'orgs'")?.exists([])?;
        if !has_token_orgs {
            conn.execute_batch("ALTER TABLE tokens ADD COLUMN orgs TEXT NOT NULL DEFAULT ''")?;
        }
        // Names of people an import brought in, who have no account here.
        for (table, column) in [("comments", "author_name"), ("comment_threads", "resolved_name")] {
            let known: bool = conn
                .prepare("SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2")?
                .exists([table, column])?;
            if !known {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT"))?;
            }
        }
        crate::tasks::init(&mut conn)?;
        Ok(Self { conn: Mutex::new(conn) })
    }

    pub(crate) fn db(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // ---- Users ----

    pub fn user_count(&self) -> AppResult<i64> {
        Ok(self.db().query_row("SELECT count(*) FROM users", [], |r| r.get(0))?)
    }

    pub fn create_user(
        &self,
        username: &str,
        display_name: &str,
        password_hash: &str,
        is_admin: bool,
    ) -> AppResult<User> {
        let username = username.trim();
        if username.is_empty() || username.chars().any(char::is_whitespace) {
            return Err(AppError::bad("a username must be non-empty and contain no spaces"));
        }
        let db = self.db();
        let taken: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE username = ?1)",
            [username],
            |r| r.get(0),
        )?;
        if taken {
            return Err(AppError::bad(format!("the username \"{username}\" is already taken")));
        }
        let user = User {
            id: new_id(),
            username: username.to_owned(),
            display_name: Some(display_name.trim()).filter(|n| !n.is_empty()).unwrap_or(username).to_owned(),
            is_admin,
            disabled: false,
            github_login: None,
            key_orgs: None,
        };
        db.execute(
            "INSERT INTO users (id, username, display_name, password_hash, is_admin, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![user.id, user.username, user.display_name, password_hash, is_admin, now_ms()],
        )?;
        Ok(user)
    }

    pub fn user(&self, id: &str) -> AppResult<User> {
        self.db()
            .query_row(&format!("SELECT {USER_COLS} FROM users WHERE id = ?1"), [id], user_from)
            .optional()?
            .ok_or(AppError::NotFound("user"))
    }

    /// The user and their password hash, for signing in.
    pub fn user_for_login(&self, username: &str) -> AppResult<Option<(User, String)>> {
        Ok(self
            .db()
            .query_row(
                &format!("SELECT {USER_COLS}, password_hash FROM users WHERE username = ?1"),
                [username.trim()],
                |row| Ok((user_from(row)?, row.get(6)?)),
            )
            .optional()?)
    }

    pub fn password_hash(&self, user_id: &str) -> AppResult<String> {
        self.db()
            .query_row("SELECT password_hash FROM users WHERE id = ?1", [user_id], |r| r.get(0))
            .optional()?
            .ok_or(AppError::NotFound("user"))
    }

    pub fn list_users(&self) -> AppResult<Vec<User>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!("SELECT {USER_COLS} FROM users ORDER BY username"))?;
        let rows = stmt.query_map([], user_from)?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn update_user(
        &self,
        id: &str,
        display_name: Option<&str>,
        password_hash: Option<&str>,
        is_admin: Option<bool>,
        disabled: Option<bool>,
    ) -> AppResult<User> {
        {
            let db = self.db();
            if let Some(name) = display_name.map(str::trim).filter(|n| !n.is_empty()) {
                db.execute("UPDATE users SET display_name = ?2 WHERE id = ?1", params![id, name])?;
            }
            if let Some(hash) = password_hash {
                db.execute("UPDATE users SET password_hash = ?2 WHERE id = ?1", params![id, hash])?;
                // A changed password signs the account out everywhere.
                db.execute("DELETE FROM tokens WHERE user_id = ?1 AND kind = 'session'", [id])?;
            }
            if let Some(admin) = is_admin {
                db.execute("UPDATE users SET is_admin = ?2 WHERE id = ?1", params![id, admin])?;
            }
            if let Some(disabled) = disabled {
                db.execute("UPDATE users SET disabled = ?2 WHERE id = ?1", params![id, disabled])?;
            }
        }
        self.user(id)
    }

    /// Deletes an account with its sessions, API tokens and memberships. What
    /// the person wrote stays, and shows them as a former member.
    pub fn delete_user(&self, id: &str) -> AppResult<()> {
        let db = self.db();
        // Checked and deleted under one lock, so that two administrators
        // deleting each other at once cannot leave the application with none.
        let last_admin: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM users WHERE id = ?1 AND is_admin = 1 AND disabled = 0)
                AND NOT EXISTS(SELECT 1 FROM users WHERE id <> ?1 AND is_admin = 1 AND disabled = 0)",
            [id],
            |r| r.get(0),
        )?;
        if last_admin {
            return Err(AppError::bad("this would delete the last administrator; add another administrator first"));
        }
        if db.execute("DELETE FROM users WHERE id = ?1", [id])? == 0 {
            return Err(AppError::NotFound("user"));
        }
        Ok(())
    }

    /// Number of administrators who can still sign in.
    pub fn active_admin_count(&self) -> AppResult<i64> {
        Ok(self.db().query_row(
            "SELECT count(*) FROM users WHERE is_admin = 1 AND disabled = 0",
            [],
            |r| r.get(0),
        )?)
    }

    // ---- GitHub ----

    /// The user a GitHub account (by its numeric id) is linked to.
    pub fn user_by_github(&self, github_id: i64) -> AppResult<Option<User>> {
        Ok(self
            .db()
            .query_row(&format!("SELECT {USER_COLS} FROM users WHERE github_id = ?1"), [github_id], user_from)
            .optional()?)
    }

    /// Links a GitHub account to a user, replacing any earlier link of
    /// theirs. A GitHub account links to one user only.
    pub fn link_github(&self, user_id: &str, github_id: i64, login: &str) -> AppResult<User> {
        {
            let db = self.db();
            let owner: Option<String> = db
                .query_row("SELECT id FROM users WHERE github_id = ?1", [github_id], |r| r.get(0))
                .optional()?;
            if owner.is_some_and(|owner| owner != user_id) {
                return Err(AppError::bad(format!(
                    "the GitHub account @{login} is already linked to another ClownNotes account"
                )));
            }
            let changed = db.execute(
                "UPDATE users SET github_id = ?2, github_login = ?3 WHERE id = ?1",
                params![user_id, github_id, login],
            )?;
            if changed == 0 {
                return Err(AppError::NotFound("user"));
            }
        }
        self.user(user_id)
    }

    pub fn unlink_github(&self, user_id: &str) -> AppResult<User> {
        self.db().execute("UPDATE users SET github_id = NULL, github_login = NULL WHERE id = ?1", [user_id])?;
        self.user(user_id)
    }

    /// Stores a sign-in step under its random key; it is usable until
    /// `expires_at`. Expired steps are dropped first.
    pub fn put_oauth_state(&self, state: &OAuthState, expires_at: i64) -> AppResult<()> {
        let db = self.db();
        db.execute("DELETE FROM oauth_states WHERE expires_at <= ?1", [now_ms()])?;
        let count: i64 = db.query_row("SELECT count(*) FROM oauth_states", [], |r| r.get(0))?;
        if count >= MAX_OAUTH_STATES {
            return Err(AppError::bad("too many sign-ins are under way; try again in a few minutes"));
        }
        if let Some(poll) = &state.poll {
            let taken: bool =
                db.query_row("SELECT EXISTS(SELECT 1 FROM oauth_states WHERE poll = ?1)", [poll], |r| r.get(0))?;
            if taken {
                return Err(AppError::bad("this sign-in was already started"));
            }
        }
        db.execute(
            "INSERT INTO oauth_states (state, purpose, user_id, return_to, poll, note, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![state.key, state.purpose, state.user_id, state.return_to, state.poll, state.note, expires_at],
        )?;
        Ok(())
    }

    /// Takes a live sign-in step of one of `purposes` by its key, so each
    /// key works once. A step a desktop app polls for is not removed but
    /// becomes `pending` for `pending_ms`, so the app keeps waiting while
    /// the server talks to GitHub; [`Store::settle_oauth_poll`] ends it.
    pub fn take_oauth_state(&self, key: &str, purposes: &[&str], pending_ms: i64) -> AppResult<Option<OAuthState>> {
        let db = self.db();
        db.execute("DELETE FROM oauth_states WHERE expires_at <= ?1", [now_ms()])?;
        let found = db
            .query_row(
                "SELECT state, purpose, user_id, return_to, poll, note FROM oauth_states WHERE state = ?1",
                [key],
                oauth_state_from,
            )
            .optional()?;
        let Some(found) = found.filter(|found| purposes.contains(&found.purpose.as_str())) else {
            return Ok(None);
        };
        if found.poll.is_some() {
            db.execute(
                "UPDATE oauth_states SET purpose = 'pending', expires_at = ?2 WHERE state = ?1",
                params![key, now_ms() + pending_ms],
            )?;
        } else {
            db.execute("DELETE FROM oauth_states WHERE state = ?1", [key])?;
        }
        Ok(Some(found))
    }

    /// Records how a desktop app's sign-in ended (`signed_in` with the user,
    /// or `refused` with the reason), for its next poll.
    pub fn settle_oauth_poll(
        &self,
        poll: &str,
        purpose: &str,
        user_id: Option<&str>,
        note: Option<&str>,
        expires_at: i64,
    ) -> AppResult<()> {
        self.db().execute(
            "UPDATE oauth_states SET purpose = ?2, user_id = ?3, note = ?4, expires_at = ?5 WHERE poll = ?1",
            params![poll, purpose, user_id, note, expires_at],
        )?;
        Ok(())
    }

    /// The live sign-in step a desktop app is waiting on, by the hash of its
    /// poll secret. Finished steps (`signed_in`, `refused`) are removed as
    /// they are read; others stay so the app keeps waiting.
    pub fn poll_oauth_state(&self, poll: &str) -> AppResult<Option<OAuthState>> {
        let db = self.db();
        db.execute("DELETE FROM oauth_states WHERE expires_at <= ?1", [now_ms()])?;
        let found = db
            .query_row(
                "SELECT state, purpose, user_id, return_to, poll, note FROM oauth_states WHERE poll = ?1",
                [poll],
                oauth_state_from,
            )
            .optional()?;
        if let Some(found) = &found
            && matches!(found.purpose.as_str(), "signed_in" | "refused")
        {
            db.execute("DELETE FROM oauth_states WHERE state = ?1", [&found.key])?;
        }
        Ok(found)
    }

    // ---- Tokens ----

    /// Creates a session (`kind = "session"`) or a personal API token
    /// (`kind = "api"`). The plain token is returned once and never stored.
    pub fn create_token(&self, user_id: &str, kind: &str, name: &str) -> AppResult<(String, ApiToken)> {
        self.create_token_for(user_id, kind, name, &[])
    }

    /// [`Store::create_token`] for an API token limited to `orgs` (empty: all).
    pub fn create_token_for(&self, user_id: &str, kind: &str, name: &str, orgs: &[Id]) -> AppResult<(String, ApiToken)> {
        let prefix = if kind == "api" { "cnp_" } else { "cns_" };
        let plain = format!("{prefix}{}", hex(&random_bytes::<32>()));
        let now = now_ms();
        let info = ApiToken {
            id: new_id(),
            name: name.trim().to_owned(),
            created_at: now,
            last_used_at: None,
            orgs: orgs.to_vec(),
        };
        let expires = (kind == "session").then_some(now + SESSION_TTL_MS);
        self.db().execute(
            "INSERT INTO tokens (id, user_id, hash, kind, name, created_at, expires_at, orgs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![info.id, user_id, token_hash(&plain), kind, info.name, now, expires, join_ids(orgs)],
        )?;
        Ok((plain, info))
    }

    /// Changes which organizations one of the user's API tokens may reach.
    pub fn set_token_orgs(&self, user_id: &str, token_id: &str, orgs: &[Id]) -> AppResult<()> {
        let changed = self.db().execute(
            "UPDATE tokens SET orgs = ?3 WHERE id = ?1 AND user_id = ?2 AND kind = 'api'",
            params![token_id, user_id, join_ids(orgs)],
        )?;
        if changed == 0 {
            return Err(AppError::NotFound("token"));
        }
        Ok(())
    }

    /// Resolves a bearer token to its user. Expired tokens and disabled users
    /// are rejected.
    pub fn authenticate(&self, token: &str) -> AppResult<Session> {
        let db = self.db();
        let now = now_ms();
        let found = db
            .query_row(
                "SELECT u.id, u.username, u.display_name, u.is_admin, u.disabled, u.github_login, t.id, t.expires_at,
                        t.kind, t.orgs
                 FROM tokens t JOIN users u ON u.id = t.user_id WHERE t.hash = ?1",
                [token_hash(token)],
                |row| {
                    Ok((
                        user_from(row)?,
                        row.get::<_, Id>(6)?,
                        row.get::<_, Option<i64>>(7)?,
                        row.get::<_, String>(8)?,
                        row.get::<_, String>(9)?,
                    ))
                },
            )
            .optional()?;
        let Some((mut user, token_id, expires_at, kind, orgs)) = found else {
            return Err(AppError::Unauthorized);
        };
        if user.disabled || expires_at.is_some_and(|at| at < now) {
            return Err(AppError::Unauthorized);
        }
        db.execute("UPDATE tokens SET last_used_at = ?2 WHERE id = ?1", params![token_id, now])?;
        let is_key = kind == "api";
        let orgs = split_ids(&orgs);
        if is_key && !orgs.is_empty() {
            user.key_orgs = Some(orgs);
        }
        Ok(Session { user, token_id, is_key })
    }

    pub fn delete_token(&self, user_id: &str, token_id: &str) -> AppResult<()> {
        self.db().execute("DELETE FROM tokens WHERE id = ?1 AND user_id = ?2", [token_id, user_id])?;
        Ok(())
    }

    pub fn list_api_tokens(&self, user_id: &str) -> AppResult<Vec<ApiToken>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, name, created_at, last_used_at, orgs FROM tokens
             WHERE user_id = ?1 AND kind = 'api' ORDER BY created_at",
        )?;
        let rows = stmt
            .query_map([user_id], |row| {
                Ok(ApiToken {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    created_at: row.get(2)?,
                    last_used_at: row.get(3)?,
                    orgs: split_ids(&row.get::<_, String>(4)?),
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    // ---- Organizations ----

    pub fn create_org(&self, name: &str) -> AppResult<Org> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::bad("an organization needs a name"));
        }
        let org = Org { id: new_id(), name: name.to_owned() };
        self.db().execute(
            "INSERT INTO orgs (id, name, created_at) VALUES (?1, ?2, ?3)",
            params![org.id, org.name, now_ms()],
        )?;
        Ok(org)
    }

    pub fn rename_org(&self, id: &str, name: &str) -> AppResult<Org> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::bad("an organization needs a name"));
        }
        let changed = self.db().execute("UPDATE orgs SET name = ?2 WHERE id = ?1", [id, name])?;
        if changed == 0 {
            return Err(AppError::NotFound("organization"));
        }
        Ok(Org { id: id.to_owned(), name: name.to_owned() })
    }

    pub fn delete_org(&self, id: &str) -> AppResult<()> {
        let changed = self.db().execute("DELETE FROM orgs WHERE id = ?1", [id])?;
        if changed == 0 {
            return Err(AppError::NotFound("organization"));
        }
        Ok(())
    }

    /// Organizations the user can open: all of them for an administrator,
    /// otherwise those the user is a member of; with a limited API token,
    /// only those of them it reaches.
    pub fn orgs_for(&self, user: &User) -> AppResult<Vec<Org>> {
        let db = self.db();
        let sql = if user.is_admin {
            "SELECT id, name FROM orgs WHERE ?1 = ?1 ORDER BY name"
        } else {
            "SELECT o.id, o.name FROM orgs o JOIN org_members m ON m.org_id = o.id
             WHERE m.user_id = ?1 ORDER BY o.name"
        };
        let mut stmt = db.prepare(sql)?;
        let rows: Vec<Org> = stmt
            .query_map([&user.id], |row| Ok(Org { id: row.get(0)?, name: row.get(1)? }))?
            .collect::<Result<_, _>>()?;
        Ok(rows.into_iter().filter(|org| within_key(user, &org.id)).collect())
    }

    pub fn org(&self, id: &str) -> AppResult<Org> {
        self.db()
            .query_row("SELECT id, name FROM orgs WHERE id = ?1", [id], |row| {
                Ok(Org { id: row.get(0)?, name: row.get(1)? })
            })
            .optional()?
            .ok_or(AppError::NotFound("organization"))
    }

    /// Whether the user may change the organization's settings: an
    /// administrator, or one of its owners.
    pub fn is_org_owner(&self, user: &User, org_id: &str) -> AppResult<bool> {
        if !within_key(user, org_id) {
            return Ok(false);
        }
        if user.is_admin {
            return self.can_access_org(user, org_id);
        }
        Ok(self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM org_members WHERE org_id = ?1 AND user_id = ?2 AND role = 'owner')",
            [org_id, &user.id],
            |r| r.get(0),
        )?)
    }

    pub fn can_access_org(&self, user: &User, org_id: &str) -> AppResult<bool> {
        if !within_key(user, org_id) {
            return Ok(false);
        }
        let db = self.db();
        if user.is_admin {
            return Ok(db.query_row("SELECT EXISTS(SELECT 1 FROM orgs WHERE id = ?1)", [org_id], |r| r.get(0))?);
        }
        Ok(db.query_row(
            "SELECT EXISTS(SELECT 1 FROM org_members WHERE org_id = ?1 AND user_id = ?2)",
            [org_id, &user.id],
            |r| r.get(0),
        )?)
    }

    pub fn org_members(&self, org_id: &str) -> AppResult<Vec<OrgMember>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT u.id, u.username, u.display_name, u.is_admin, u.disabled, u.github_login, m.role
             FROM org_members m JOIN users u ON u.id = m.user_id
             WHERE m.org_id = ?1 ORDER BY u.username",
        )?;
        let rows = stmt
            .query_map([org_id], |row| Ok(OrgMember { user: user_from(row)?, role: row.get(6)? }))?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn add_member(&self, org_id: &str, user_id: &str, role: &str) -> AppResult<()> {
        if role != "owner" && role != "member" {
            return Err(AppError::bad("a role is either \"owner\" or \"member\""));
        }
        let db = self.db();
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM orgs WHERE id = ?1) AND EXISTS(SELECT 1 FROM users WHERE id = ?2)",
            [org_id, user_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(AppError::NotFound("organization or user"));
        }
        db.execute(
            "INSERT INTO org_members (org_id, user_id, role) VALUES (?1, ?2, ?3)
             ON CONFLICT (org_id, user_id) DO UPDATE SET role = excluded.role",
            [org_id, user_id, role],
        )?;
        Ok(())
    }

    pub fn remove_member(&self, org_id: &str, user_id: &str) -> AppResult<()> {
        self.db().execute("DELETE FROM org_members WHERE org_id = ?1 AND user_id = ?2", [org_id, user_id])?;
        Ok(())
    }

    // ---- Pages ----

    pub fn pages(&self, org_id: &str) -> AppResult<Vec<PageMeta>> {
        let db = self.db();
        let mut stmt = db.prepare(&format!(
            "SELECT {PAGE_COLS} FROM pages WHERE org_id = ?1 AND deleted_at IS NULL
             ORDER BY parent_id, position"
        ))?;
        let rows = stmt.query_map([org_id], page_from)?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// A page that has not been deleted.
    pub fn page(&self, id: &str) -> AppResult<PageMeta> {
        Self::page_in(&self.db(), id)?.ok_or(AppError::NotFound("page"))
    }

    fn page_in(db: &Connection, id: &str) -> AppResult<Option<PageMeta>> {
        Ok(db
            .query_row(
                &format!("SELECT {PAGE_COLS} FROM pages WHERE id = ?1 AND deleted_at IS NULL"),
                [id],
                page_from,
            )
            .optional()?)
    }

    // ---- Public links ----

    /// The token of the public link on exactly this page, if it has one.
    pub fn share_of(&self, page_id: &str) -> AppResult<Option<String>> {
        Ok(self.db().query_row("SELECT token FROM shares WHERE page_id = ?1", [page_id], |r| r.get(0)).optional()?)
    }

    /// Creates the page's public link, or returns the one it already has.
    pub fn create_share(&self, page_id: &str, user_id: &str) -> AppResult<String> {
        let db = self.db();
        db.execute(
            "INSERT INTO shares (token, page_id, created_by, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (page_id) DO NOTHING",
            params![format!("cnl_{}", hex(&random_bytes::<24>())), page_id, user_id, now_ms()],
        )?;
        Ok(db.query_row("SELECT token FROM shares WHERE page_id = ?1", [page_id], |r| r.get(0))?)
    }

    pub fn delete_share(&self, page_id: &str) -> AppResult<()> {
        self.db().execute("DELETE FROM shares WHERE page_id = ?1", [page_id])?;
        Ok(())
    }

    /// Ids of the organization's pages that have a public link of their own.
    pub fn shared_pages(&self, org_id: &str) -> AppResult<Vec<Id>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT s.page_id FROM shares s JOIN pages p ON p.id = s.page_id
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL",
        )?;
        let rows = stmt.query_map([org_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The token of the organization's published documentation, if it is.
    pub fn org_share_of(&self, org_id: &str) -> AppResult<Option<String>> {
        Ok(self.db().query_row("SELECT token FROM org_shares WHERE org_id = ?1", [org_id], |r| r.get(0)).optional()?)
    }

    /// Publishes the organization, or returns the link it already has.
    pub fn create_org_share(&self, org_id: &str, user_id: &str) -> AppResult<String> {
        let db = self.db();
        db.execute(
            "INSERT INTO org_shares (org_id, token, created_by, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (org_id) DO NOTHING",
            params![org_id, format!("cno_{}", hex(&random_bytes::<24>())), user_id, now_ms()],
        )?;
        Ok(db.query_row("SELECT token FROM org_shares WHERE org_id = ?1", [org_id], |r| r.get(0))?)
    }

    pub fn delete_org_share(&self, org_id: &str) -> AppResult<()> {
        self.db().execute("DELETE FROM org_shares WHERE org_id = ?1", [org_id])?;
        Ok(())
    }

    /// What a public link covers: a page and what is below it, or a whole
    /// published organization.
    pub fn share_scope(&self, token: &str) -> AppResult<ShareScope> {
        if let Ok(page) = self.shared_root(token) {
            return Ok(ShareScope::Page(page));
        }
        let db = self.db();
        db.query_row(
            "SELECT o.id, o.name FROM org_shares s JOIN orgs o ON o.id = s.org_id WHERE s.token = ?1",
            [token],
            |r| Ok(ShareScope::Org(Org { id: r.get(0)?, name: r.get(1)? })),
        )
        .optional()?
        .ok_or(AppError::NotFound("shared page"))
    }

    /// The page a public link points at. A link to a deleted page is dead.
    pub fn shared_root(&self, token: &str) -> AppResult<PageMeta> {
        let db = self.db();
        let page_id: Option<Id> =
            db.query_row("SELECT page_id FROM shares WHERE token = ?1", [token], |r| r.get(0)).optional()?;
        page_id.and_then(|id| Self::page_in(&db, &id).transpose()).transpose()?.ok_or(AppError::NotFound("shared page"))
    }

    pub fn markdown(&self, page_id: &str) -> AppResult<String> {
        self.db()
            .query_row("SELECT markdown FROM pages WHERE id = ?1", [page_id], |r| r.get(0))
            .optional()?
            .ok_or(AppError::NotFound("page"))
    }

    /// Inserts a page as the last child of `parent_id`.
    pub fn create_page(
        &self,
        org_id: &str,
        parent_id: Option<&str>,
        title: &str,
        created_by: &str,
    ) -> AppResult<PageMeta> {
        let db = self.db();
        if let Some(parent_id) = parent_id {
            let parent = Self::page_in(&db, parent_id)?.ok_or(AppError::NotFound("parent page"))?;
            if parent.org_id != org_id {
                return Err(AppError::bad("the parent page belongs to another organization"));
            }
        }
        let last: Option<f64> = db.query_row(
            "SELECT max(position) FROM pages WHERE org_id = ?1 AND parent_id IS ?2 AND deleted_at IS NULL",
            params![org_id, parent_id],
            |r| r.get(0),
        )?;
        let now = now_ms();
        let title = clean_title(title);
        let page = PageMeta {
            id: new_id(),
            org_id: org_id.to_owned(),
            parent_id: parent_id.map(str::to_owned),
            position: position_between(last, None),
            title,
            icon: None,
            whiteboard: false,
            created_at: now,
            updated_at: now,
        };
        db.execute(
            "INSERT INTO pages (id, org_id, parent_id, position, title, title_key, created_by, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
            params![
                page.id,
                page.org_id,
                page.parent_id,
                page.position,
                page.title,
                normalize_title(&page.title),
                created_by,
                now
            ],
        )?;
        Ok(page)
    }

    pub fn set_title(&self, page_id: &str, title: &str) -> AppResult<()> {
        let title = clean_title(title);
        self.db().execute(
            "UPDATE pages SET title = ?2, title_key = ?3, updated_at = ?4 WHERE id = ?1",
            params![page_id, title, normalize_title(&title), now_ms()],
        )?;
        Ok(())
    }

    pub fn set_whiteboard(&self, page_id: &str, whiteboard: bool) -> AppResult<()> {
        self.db().execute(
            "UPDATE pages SET whiteboard = ?2, updated_at = ?3 WHERE id = ?1",
            params![page_id, whiteboard as i64, now_ms()],
        )?;
        Ok(())
    }

    pub fn set_icon(&self, page_id: &str, icon: Option<&str>) -> AppResult<()> {
        self.db().execute(
            "UPDATE pages SET icon = ?2, updated_at = ?3 WHERE id = ?1",
            params![page_id, icon, now_ms()],
        )?;
        Ok(())
    }

    /// Moves a page under `parent_id` (or to the top level), placing it after
    /// `after_id`, last when `append` is set, or first otherwise.
    pub fn move_page(
        &self,
        page_id: &str,
        parent_id: Option<&str>,
        after_id: Option<&str>,
        append: bool,
    ) -> AppResult<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let page = Self::page_in(&tx, page_id)?.ok_or(AppError::NotFound("page"))?;
        // A page cannot become its own descendant.
        let mut cursor = parent_id.map(str::to_owned);
        while let Some(id) = cursor {
            if id == page_id {
                return Err(AppError::bad("a page cannot be moved inside itself or its own sub-pages"));
            }
            let ancestor = Self::page_in(&tx, &id)?.ok_or(AppError::NotFound("parent page"))?;
            if ancestor.org_id != page.org_id {
                return Err(AppError::bad("the parent page belongs to another organization"));
            }
            cursor = ancestor.parent_id;
        }
        let siblings: Vec<(Id, f64)> = {
            let mut stmt = tx.prepare(
                "SELECT id, position FROM pages
                 WHERE org_id = ?1 AND parent_id IS ?2 AND deleted_at IS NULL AND id != ?3
                 ORDER BY position, id",
            )?;
            stmt.query_map(params![page.org_id, parent_id, page_id], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?
        };
        let index = match after_id {
            Some(after) => {
                siblings
                    .iter()
                    .position(|(id, _)| id == after)
                    .ok_or_else(|| AppError::bad("the page to insert after is not a child of that parent"))?
                    + 1
            }
            None if append => siblings.len(),
            None => 0,
        };
        let before = index.checked_sub(1).map(|i| siblings[i].1);
        let after = siblings.get(index).map(|s| s.1);
        let now = now_ms();
        let crowded = matches!((before, after), (Some(b), Some(a)) if a - b < MIN_GAP);
        let position = if crowded {
            // No room left between the neighbours: renumber the whole row.
            let mut order: Vec<&str> = siblings.iter().map(|(id, _)| id.as_str()).collect();
            order.insert(index, page_id);
            for (i, id) in order.iter().enumerate() {
                tx.execute(
                    "UPDATE pages SET position = ?2 WHERE id = ?1",
                    params![id, (i + 1) as f64 * POSITION_STEP],
                )?;
            }
            (index + 1) as f64 * POSITION_STEP
        } else {
            position_between(before, after)
        };
        tx.execute(
            "UPDATE pages SET parent_id = ?2, position = ?3, updated_at = ?4 WHERE id = ?1",
            params![page_id, parent_id, position, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Moves a page and everything under it to the trash.
    pub fn trash_page(&self, page_id: &str) -> AppResult<()> {
        self.db().execute(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT p.id FROM pages p JOIN sub ON p.parent_id = sub.id WHERE p.deleted_at IS NULL
             )
             UPDATE pages SET deleted_at = ?2 WHERE id IN (SELECT id FROM sub) AND deleted_at IS NULL",
            params![page_id, now_ms()],
        )?;
        Ok(())
    }

    /// Trashed pages whose parent is not itself in the trash — the entries a
    /// user can restore; restoring one brings its sub-pages back with it.
    pub fn trash(&self, org_id: &str) -> AppResult<Vec<TrashedPage>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT p.id, p.title, p.deleted_at FROM pages p
             LEFT JOIN pages parent ON parent.id = p.parent_id
             WHERE p.org_id = ?1 AND p.deleted_at IS NOT NULL
               AND (parent.id IS NULL OR parent.deleted_at IS NULL OR parent.deleted_at != p.deleted_at)
             ORDER BY p.deleted_at DESC",
        )?;
        let rows = stmt
            .query_map([org_id], |row| {
                Ok(TrashedPage { id: row.get(0)?, title: row.get(1)?, deleted_at: row.get(2)? })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Deletes a trashed page for good, with the sub-pages trashed with it.
    /// Returns the pages deleted.
    pub fn purge_page(&self, page_id: &str) -> AppResult<Vec<Id>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let stamp: Option<Option<i64>> =
            tx.query_row("SELECT deleted_at FROM pages WHERE id = ?1", [page_id], |r| r.get(0)).optional()?;
        let Some(Some(stamp)) = stamp else {
            return Err(AppError::NotFound("trashed page"));
        };
        let ids: Vec<Id> = tx
            .prepare(
                "WITH RECURSIVE sub(id) AS (
                     SELECT ?1
                     UNION ALL
                     SELECT p.id FROM pages p JOIN sub ON p.parent_id = sub.id WHERE p.deleted_at = ?2
                 )
                 SELECT id FROM sub",
            )?
            .query_map(params![page_id, stamp], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Self::delete_for_good(&tx, &ids)?;
        tx.commit()?;
        Ok(ids)
    }

    /// Deletes for good the pages in an organization's trash, or with
    /// `org_id` `None` those of every organization trashed before `before`.
    /// Returns the pages deleted.
    pub fn purge_trash(&self, org_id: Option<&str>, before: Option<i64>) -> AppResult<Vec<Id>> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let ids: Vec<Id> = tx
            .prepare(
                "SELECT id FROM pages WHERE deleted_at IS NOT NULL
                   AND (?1 IS NULL OR org_id = ?1) AND (?2 IS NULL OR deleted_at < ?2)",
            )?
            .query_map(params![org_id, before], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        Self::delete_for_good(&tx, &ids)?;
        tx.commit()?;
        Ok(ids)
    }

    /// Deletes the pages with their documents, history, links and shares.
    /// Pages under them that are not deleted with them (trashed earlier on
    /// their own) stay in the trash, at the top level.
    fn delete_for_good(tx: &Connection, ids: &[Id]) -> AppResult<()> {
        let group: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        for id in ids {
            let children: Vec<Id> = tx
                .prepare("SELECT id FROM pages WHERE parent_id = ?1")?
                .query_map([id], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            for child in children.iter().filter(|child| !group.contains(child.as_str())) {
                tx.execute("UPDATE pages SET parent_id = NULL WHERE id = ?1", [child])?;
            }
        }
        for id in ids {
            tx.execute("DELETE FROM pages WHERE id = ?1", [id])?;
        }
        Ok(())
    }

    /// The organization of a page whether or not it is in the trash.
    pub fn org_of_any_page(&self, page_id: &str) -> AppResult<Id> {
        self.db()
            .query_row("SELECT org_id FROM pages WHERE id = ?1", [page_id], |r| r.get(0))
            .optional()?
            .ok_or(AppError::NotFound("page"))
    }

    /// Restores a trashed page together with the sub-pages trashed with it.
    /// If its parent is gone or still trashed, it returns to the top level.
    pub fn restore_page(&self, page_id: &str) -> AppResult<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let found: Option<(Option<Id>, Option<i64>)> = tx
            .query_row("SELECT parent_id, deleted_at FROM pages WHERE id = ?1", [page_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((parent_id, Some(stamp))) = found else {
            return Err(AppError::NotFound("trashed page"));
        };
        let parent_alive = match &parent_id {
            Some(parent) => Self::page_in(&tx, parent)?.is_some(),
            None => true,
        };
        if !parent_alive {
            tx.execute("UPDATE pages SET parent_id = NULL WHERE id = ?1", [page_id])?;
        }
        tx.execute(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT p.id FROM pages p JOIN sub ON p.parent_id = sub.id WHERE p.deleted_at = ?2
             )
             UPDATE pages SET deleted_at = NULL WHERE id IN (SELECT id FROM sub)",
            params![page_id, stamp],
        )?;
        tx.commit()?;
        Ok(())
    }

    // ---- Documents ----

    /// The stored snapshot (possibly empty) and the updates received after it.
    pub fn load_doc(&self, page_id: &str) -> AppResult<(Vec<u8>, Vec<Vec<u8>>)> {
        let db = self.db();
        let snapshot: Option<Vec<u8>> = db
            .query_row("SELECT snapshot FROM page_docs WHERE page_id = ?1", [page_id], |r| r.get(0))
            .optional()?;
        let mut stmt = db.prepare("SELECT data FROM page_updates WHERE page_id = ?1 ORDER BY seq")?;
        let updates = stmt.query_map([page_id], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok((snapshot.unwrap_or_default(), updates))
    }

    pub fn append_update(&self, page_id: &str, data: &[u8]) -> AppResult<()> {
        self.db().execute("INSERT INTO page_updates (page_id, data) VALUES (?1, ?2)", params![page_id, data])?;
        Ok(())
    }

    /// Replaces the stored snapshot and drops the updates it now contains.
    pub fn compact_doc(&self, page_id: &str, snapshot: &[u8]) -> AppResult<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO page_docs (page_id, snapshot) VALUES (?1, ?2)
             ON CONFLICT (page_id) DO UPDATE SET snapshot = excluded.snapshot",
            params![page_id, snapshot],
        )?;
        tx.execute("DELETE FROM page_updates WHERE page_id = ?1", [page_id])?;
        tx.commit()?;
        Ok(())
    }

    /// Stores what was derived from a page's document, and returns what of it
    /// changed.
    pub fn set_derived(
        &self,
        page_id: &str,
        markdown: &str,
        links: &[ParsedLink],
        board: &Board,
    ) -> AppResult<Derived> {
        // The signature captures everything relations are built from, so an
        // edit that leaves it unchanged can skip rewriting the index tables.
        let mut sig = String::new();
        for link in links {
            match &link.target {
                LinkTarget::Id(id) => sig.push_str(&format!("i:{id}\n")),
                LinkTarget::Title(title) => sig.push_str(&format!("t:{}\n", normalize_title(title))),
            }
        }
        for node in &board.nodes {
            sig.push_str(&format!("n:{}:{:?}:{:?}:{}\n", node.id, node.kind, node.page_id, node.text));
        }
        for edge in &board.edges {
            sig.push_str(&format!("e:{}:{}:{}:{}\n", edge.id, edge.from, edge.to, edge.label));
        }

        let mut db = self.db();
        let tx = db.transaction()?;
        let previous: Option<(String, String)> = tx
            .query_row("SELECT markdown, relations_sig FROM pages WHERE id = ?1", [page_id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((old_markdown, old_sig)) = previous else {
            return Err(AppError::NotFound("page"));
        };
        if old_markdown != markdown {
            tx.execute(
                "UPDATE pages SET markdown = ?2, updated_at = ?3 WHERE id = ?1",
                params![page_id, markdown, now_ms()],
            )?;
        }
        let changed = old_sig != sig;
        if changed {
            tx.execute("UPDATE pages SET relations_sig = ?2 WHERE id = ?1", [page_id, &sig])?;
            tx.execute("DELETE FROM links WHERE src = ?1", [page_id])?;
            tx.execute("DELETE FROM board_nodes WHERE board_id = ?1", [page_id])?;
            tx.execute("DELETE FROM board_edges WHERE board_id = ?1", [page_id])?;
            let mut seen = HashSet::new();
            for link in links {
                let (by_id, target, raw) = match &link.target {
                    LinkTarget::Id(id) => (true, id.clone(), link.alias.clone().unwrap_or_default()),
                    LinkTarget::Title(title) => (false, normalize_title(title), title.clone()),
                };
                if seen.insert((by_id, target.clone())) {
                    tx.execute(
                        "INSERT INTO links (src, by_id, target, raw) VALUES (?1, ?2, ?3, ?4)",
                        params![page_id, by_id, target, raw],
                    )?;
                }
            }
            for node in &board.nodes {
                let kind = if node.kind == NodeKind::Page { "page" } else { "text" };
                tx.execute(
                    "INSERT INTO board_nodes (board_id, node_id, kind, page_id, text) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![page_id, node.id, kind, node.page_id, node.text],
                )?;
            }
            for edge in &board.edges {
                tx.execute(
                    "INSERT INTO board_edges (board_id, edge_id, from_node, to_node, label) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![page_id, edge.id, edge.from, edge.to, edge.label],
                )?;
            }
        }
        let tasks = crate::tasks::save(&tx, page_id, markdown, board)?;
        tx.commit()?;
        Ok(Derived { relations: changed, tasks })
    }

    // ---- Relations ----

    /// A live page of `org_id`; ids from other organizations resolve to nothing.
    fn brief_in(db: &Connection, org_id: &str, page_id: &str) -> AppResult<Option<PageBrief>> {
        Ok(db
            .query_row(
                "SELECT id, title FROM pages WHERE id = ?1 AND org_id = ?2 AND deleted_at IS NULL",
                [page_id, org_id],
                |r| Ok(PageBrief { id: r.get(0)?, title: r.get(1)? }),
            )
            .optional()?)
    }

    /// The page a title names: the oldest live page with that title.
    fn resolve_title_in(db: &Connection, org_id: &str, title_key: &str) -> AppResult<Option<PageBrief>> {
        Ok(db
            .query_row(
                "SELECT id, title FROM pages WHERE org_id = ?1 AND title_key = ?2 AND deleted_at IS NULL
                 ORDER BY created_at, id LIMIT 1",
                [org_id, title_key],
                |r| Ok(PageBrief { id: r.get(0)?, title: r.get(1)? }),
            )
            .optional()?)
    }

    pub fn resolve_title(&self, org_id: &str, title: &str) -> AppResult<Option<PageBrief>> {
        Self::resolve_title_in(&self.db(), org_id, &normalize_title(title))
    }

    /// Ids of pages whose body links to `title` by name.
    pub fn pages_linking_to_title(&self, org_id: &str, title: &str) -> AppResult<Vec<Id>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT DISTINCT l.src FROM links l JOIN pages p ON p.id = l.src
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL AND l.by_id = 0 AND l.target = ?2",
        )?;
        let rows = stmt.query_map([org_id, &normalize_title(title)], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    pub fn relations(&self, page: &PageMeta) -> AppResult<PageRelations> {
        let db = self.db();
        let mut rel = PageRelations::default();

        let mut cursor = page.parent_id.clone();
        while let Some(id) = cursor {
            let Some(parent) = Self::page_in(&db, &id)? else { break };
            rel.ancestors.push(PageBrief { id: parent.id, title: parent.title });
            cursor = parent.parent_id;
        }
        rel.ancestors.reverse();

        {
            let mut stmt = db.prepare(
                "SELECT id, title FROM pages WHERE parent_id = ?1 AND deleted_at IS NULL ORDER BY position, id",
            )?;
            rel.children = stmt
                .query_map([&page.id], |r| Ok(PageBrief { id: r.get(0)?, title: r.get(1)? }))?
                .collect::<Result<_, _>>()?;
        }

        // Links written in this page's body.
        {
            let mut stmt = db.prepare("SELECT by_id, target, raw FROM links WHERE src = ?1 ORDER BY rowid")?;
            let rows: Vec<(bool, String, String)> = stmt
                .query_map([&page.id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            let mut seen = HashSet::new();
            for (by_id, target, raw) in rows {
                let resolved = if by_id {
                    Self::brief_in(&db, &page.org_id, &target)?
                } else {
                    Self::resolve_title_in(&db, &page.org_id, &target)?
                };
                let key = resolved.as_ref().map_or_else(|| format!("?{target}"), |p| p.id.clone());
                if !seen.insert(key) {
                    continue;
                }
                rel.outgoing.push(Relation {
                    kind: LinkKind::Wikilink,
                    target_title: resolved.is_none().then_some(raw),
                    page: resolved,
                    label: None,
                    board: None,
                });
            }
        }

        // Links in other pages' bodies that point here.
        {
            let title_key = normalize_title(&page.title);
            let names_this_page =
                Self::resolve_title_in(&db, &page.org_id, &title_key)?.is_some_and(|p| p.id == page.id);
            let mut stmt = db.prepare(
                "SELECT DISTINCT p.id, p.title FROM links l JOIN pages p ON p.id = l.src
                 WHERE p.org_id = ?1 AND p.deleted_at IS NULL AND p.id != ?2
                   AND ((l.by_id = 1 AND l.target = ?2) OR (l.by_id = 0 AND ?4 AND l.target = ?3))
                 ORDER BY p.title",
            )?;
            let rows: Vec<PageBrief> = stmt
                .query_map(params![page.org_id, page.id, title_key, names_this_page], |r| {
                    Ok(PageBrief { id: r.get(0)?, title: r.get(1)? })
                })?
                .collect::<Result<_, _>>()?;
            rel.incoming.extend(rows.into_iter().map(|source| Relation {
                kind: LinkKind::Wikilink,
                page: Some(source),
                target_title: None,
                label: None,
                board: None,
            }));
        }

        // Cards on this page's own whiteboard.
        {
            let mut stmt = db.prepare(
                "SELECT DISTINCT page_id FROM board_nodes
                 WHERE board_id = ?1 AND kind = 'page' AND page_id IS NOT NULL AND page_id != ?1",
            )?;
            let ids: Vec<Id> = stmt.query_map([&page.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
            let this = PageBrief { id: page.id.clone(), title: page.title.clone() };
            for id in ids {
                if let Some(card) = Self::brief_in(&db, &page.org_id, &id)? {
                    rel.outgoing.push(Relation {
                        kind: LinkKind::BoardCard,
                        page: Some(card),
                        target_title: None,
                        label: None,
                        board: Some(this.clone()),
                    });
                }
            }
        }

        // Whiteboards of other pages that show this page as a card.
        {
            let mut stmt = db.prepare(
                "SELECT DISTINCT board_id FROM board_nodes WHERE page_id = ?1 AND kind = 'page' AND board_id != ?1",
            )?;
            let ids: Vec<Id> = stmt.query_map([&page.id], |r| r.get(0))?.collect::<Result<_, _>>()?;
            for id in ids {
                if let Some(board) = Self::brief_in(&db, &page.org_id, &id)? {
                    rel.incoming.push(Relation {
                        kind: LinkKind::BoardCard,
                        page: Some(board.clone()),
                        target_title: None,
                        label: None,
                        board: Some(board),
                    });
                }
            }
        }

        // Connectors on any whiteboard that start or end at a card of this page.
        {
            let mut stmt = db.prepare(
                "SELECT e.board_id, e.label, a.page_id, a.text, b.page_id, b.text
                 FROM board_edges e
                 JOIN board_nodes a ON a.board_id = e.board_id AND a.node_id = e.from_node
                 JOIN board_nodes b ON b.board_id = e.board_id AND b.node_id = e.to_node
                 WHERE a.page_id = ?1 OR b.page_id = ?1
                 ORDER BY e.board_id, e.edge_id",
            )?;
            type EdgeRow = (Id, String, Option<Id>, String, Option<Id>, String);
            let rows: Vec<EdgeRow> = stmt
                .query_map([&page.id], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
                })?
                .collect::<Result<_, _>>()?;
            for (board_id, label, from_page, from_text, to_page, to_text) in rows {
                let Some(board) = Self::brief_in(&db, &page.org_id, &board_id)? else { continue };
                let label = Some(label).filter(|l| !l.is_empty());
                let other_end = |other_page: Option<Id>, other_text: String| -> AppResult<Option<Relation>> {
                    let other = match &other_page {
                        Some(id) => Self::brief_in(&db, &page.org_id, id)?,
                        None => None,
                    };
                    if other_page.is_some() && other.is_none() {
                        return Ok(None); // the other card's page was deleted
                    }
                    Ok(Some(Relation {
                        kind: LinkKind::BoardEdge,
                        target_title: other.is_none().then_some(other_text),
                        page: other,
                        label: label.clone(),
                        board: Some(board.clone()),
                    }))
                };
                if from_page.as_deref() == Some(page.id.as_str())
                    && let Some(relation) = other_end(to_page.clone(), to_text)?
                {
                    rel.outgoing.push(relation);
                }
                if to_page.as_deref() == Some(page.id.as_str())
                    && let Some(relation) = other_end(from_page, from_text)?
                {
                    rel.incoming.push(relation);
                }
            }
        }
        Ok(rel)
    }

    /// Every page of an organization and every connection between two pages.
    pub fn graph(&self, org_id: &str) -> AppResult<OrgGraph> {
        let pages = self.pages(org_id)?;
        let live: HashSet<&str> = pages.iter().map(|p| p.id.as_str()).collect();
        let db = self.db();
        let mut graph = OrgGraph::default();
        for page in &pages {
            graph.pages.push(GraphPage {
                id: page.id.clone(),
                title: page.title.clone(),
                parent_id: page.parent_id.clone(),
            });
            if let Some(parent) = &page.parent_id {
                graph.edges.push(GraphEdge {
                    from: parent.clone(),
                    to: page.id.clone(),
                    kind: "parent".into(),
                    label: None,
                    board: None,
                });
            }
        }

        let mut stmt = db.prepare(
            "SELECT l.src, l.by_id, l.target FROM links l JOIN pages p ON p.id = l.src
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL ORDER BY l.rowid",
        )?;
        let links: Vec<(Id, bool, String)> = stmt
            .query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?;
        let mut seen = HashSet::new();
        for (src, by_id, target) in links {
            let to = if by_id {
                Some(target).filter(|id| live.contains(id.as_str()))
            } else {
                Self::resolve_title_in(&db, org_id, &target)?.map(|p| p.id)
            };
            if let Some(to) = to
                && seen.insert((src.clone(), to.clone()))
            {
                graph.edges.push(GraphEdge { from: src, to, kind: "wikilink".into(), label: None, board: None });
            }
        }

        let mut stmt = db.prepare(
            "SELECT DISTINCT n.board_id, n.page_id FROM board_nodes n JOIN pages p ON p.id = n.board_id
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL AND n.kind = 'page' AND n.page_id IS NOT NULL",
        )?;
        let cards: Vec<(Id, Id)> =
            stmt.query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_, _>>()?;
        for (board, card) in cards {
            if board != card && live.contains(card.as_str()) {
                graph.edges.push(GraphEdge {
                    from: board.clone(),
                    to: card,
                    kind: "board_card".into(),
                    label: None,
                    board: Some(board),
                });
            }
        }

        let mut stmt = db.prepare(
            "SELECT e.board_id, a.page_id, b.page_id, e.label
             FROM board_edges e
             JOIN pages p ON p.id = e.board_id
             JOIN board_nodes a ON a.board_id = e.board_id AND a.node_id = e.from_node
             JOIN board_nodes b ON b.board_id = e.board_id AND b.node_id = e.to_node
             WHERE p.org_id = ?1 AND p.deleted_at IS NULL AND a.page_id IS NOT NULL AND b.page_id IS NOT NULL
             ORDER BY e.board_id, e.edge_id",
        )?;
        let edges: Vec<(Id, Id, Id, String)> = stmt
            .query_map([org_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?;
        for (board, from, to, label) in edges {
            if live.contains(from.as_str()) && live.contains(to.as_str()) {
                graph.edges.push(GraphEdge {
                    from,
                    to,
                    kind: "board_edge".into(),
                    label: Some(label).filter(|l| !l.is_empty()),
                    board: Some(board),
                });
            }
        }
        Ok(graph)
    }

    // ---- Uploaded files ----

    #[allow(clippy::too_many_arguments)]
    pub fn add_blob(
        &self,
        org_id: &str,
        name: &str,
        mime: &str,
        size: i64,
        sha256: &str,
        created_by: &str,
    ) -> AppResult<BlobInfo> {
        let id = format!("{}{}", new_id(), new_id());
        let now = now_ms();
        self.db().execute(
            "INSERT INTO blobs (id, org_id, name, mime, size, sha256, created_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![id, org_id, name, mime, size, sha256, created_by, now],
        )?;
        self.blob(&id).map(|(info, _)| info)
    }

    /// A file and the name of its bytes on disk.
    pub fn blob(&self, id: &str) -> AppResult<(BlobInfo, String)> {
        self.db()
            .query_row(
                "SELECT b.id, b.org_id, b.name, b.mime, b.size, b.created_at, u.display_name, b.sha256
                 FROM blobs b LEFT JOIN users u ON u.id = b.created_by WHERE b.id = ?1",
                [id],
                |r| Ok((blob_from(r)?, r.get(7)?)),
            )
            .optional()?
            .ok_or(AppError::NotFound("file"))
    }

    /// The organization's files, oldest first, each with the name of its
    /// bytes on disk; `used_in` is left empty.
    pub fn blob_files(&self, org_id: &str) -> AppResult<Vec<(BlobInfo, String)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT b.id, b.org_id, b.name, b.mime, b.size, b.created_at, u.display_name, b.sha256
             FROM blobs b LEFT JOIN users u ON u.id = b.created_by
             WHERE b.org_id = ?1 ORDER BY b.created_at, b.id",
        )?;
        let rows = stmt.query_map([org_id], |r| Ok((blob_from(r)?, r.get(7)?)))?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// The organization's files, newest first, each with the pages using it
    /// in their note or on their whiteboard (pictures on a whiteboard are
    /// in its cards' text), live pages and pages in the trash apart.
    pub fn blobs(&self, org_id: &str) -> AppResult<Vec<BlobInfo>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT b.id, b.org_id, b.name, b.mime, b.size, b.created_at, u.display_name
             FROM blobs b LEFT JOIN users u ON u.id = b.created_by
             WHERE b.org_id = ?1 ORDER BY b.created_at DESC",
        )?;
        let mut blobs: Vec<BlobInfo> = stmt.query_map([org_id], blob_from)?.collect::<Result<_, _>>()?;
        let mut used = db.prepare(
            "SELECT p.id, p.title, p.deleted_at IS NOT NULL FROM pages p
             WHERE p.org_id = ?1
               AND (instr(p.markdown, ?2) > 0
                    OR EXISTS (SELECT 1 FROM board_nodes n WHERE n.board_id = p.id AND instr(n.text, ?2) > 0))
             ORDER BY p.title",
        )?;
        for blob in &mut blobs {
            let pages: Vec<(PageBrief, bool)> = used
                .query_map([org_id, &blob.id], |r| Ok((PageBrief { id: r.get(0)?, title: r.get(1)? }, r.get(2)?)))?
                .collect::<Result<_, _>>()?;
            for (page, trashed) in pages {
                if trashed { blob.in_trash.push(page) } else { blob.used_in.push(page) }
            }
        }
        Ok(blobs)
    }

    /// Forgets a file. Returns the name of its bytes on disk when no other
    /// file has the same content, so the caller can delete them.
    pub fn delete_blob(&self, id: &str) -> AppResult<Option<String>> {
        let db = self.db();
        let sha: String = db
            .query_row("SELECT sha256 FROM blobs WHERE id = ?1", [id], |r| r.get(0))
            .optional()?
            .ok_or(AppError::NotFound("file"))?;
        db.execute("DELETE FROM blobs WHERE id = ?1", [id])?;
        let shared: bool = db.query_row("SELECT EXISTS(SELECT 1 FROM blobs WHERE sha256 = ?1)", [&sha], |r| r.get(0))?;
        Ok((!shared).then_some(sha))
    }

    /// Names of every file's bytes, to find files on disk nothing refers to.
    pub fn blob_hashes(&self) -> AppResult<HashSet<String>> {
        let db = self.db();
        let mut stmt = db.prepare("SELECT DISTINCT sha256 FROM blobs")?;
        let rows = stmt.query_map([], |r| r.get(0))?.collect::<Result<_, _>>()?;
        Ok(rows)
    }

    /// Whether a page under `root` (or `root` itself) refers to the file in
    /// its note: what lets a public link show it.
    pub fn blob_in_subtree(&self, root: &str, blob_id: &str) -> AppResult<bool> {
        Ok(self.db().query_row(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?1
                 UNION ALL
                 SELECT p.id FROM pages p JOIN sub ON p.parent_id = sub.id WHERE p.deleted_at IS NULL
             )
             SELECT EXISTS(SELECT 1 FROM pages WHERE id IN (SELECT id FROM sub) AND instr(markdown, ?2) > 0)",
            [root, blob_id],
            |r| r.get(0),
        )?)
    }

    /// Every organization with how much it stores.
    pub fn storage(&self) -> AppResult<Vec<OrgStorage>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT o.id, o.name,
                    (SELECT count(*) FROM blobs b WHERE b.org_id = o.id),
                    (SELECT coalesce(sum(size), 0) FROM blobs b WHERE b.org_id = o.id),
                    (SELECT count(*) FROM pages p WHERE p.org_id = o.id AND p.deleted_at IS NULL)
             FROM orgs o ORDER BY o.name",
        )?;
        let rows = stmt
            .query_map([], |r| {
                Ok(OrgStorage {
                    org: Org { id: r.get(0)?, name: r.get(1)? },
                    files: r.get(2)?,
                    bytes: r.get(3)?,
                    pages: r.get(4)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(rows)
    }

    // ---- Page history ----

    /// When the newest saved version of a page was saved, if it has any.
    pub fn last_version_at(&self, page_id: &str) -> AppResult<Option<i64>> {
        Ok(self.db().query_row("SELECT max(saved_at) FROM page_versions WHERE page_id = ?1", [page_id], |r| r.get(0))?)
    }

    /// Saves a state of a page, unless it is the same as the newest one.
    /// `created_at` is when the page reached that state.
    pub fn save_version(
        &self,
        page_id: &str,
        created_at: i64,
        markdown: &str,
        board: &Board,
        editors: &[Id],
        reason: &str,
    ) -> AppResult<bool> {
        let board = serde_json::to_string(board).map_err(|e| AppError::Internal(e.to_string()))?;
        let mut db = self.db();
        let tx = db.transaction()?;
        let newest: Option<(String, String)> = tx
            .query_row(
                "SELECT markdown, board FROM page_versions WHERE page_id = ?1 ORDER BY saved_at DESC LIMIT 1",
                [page_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if newest.is_some_and(|(m, b)| m == markdown && b == board) {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO page_versions (id, page_id, created_at, saved_at, markdown, board, editors, reason)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![new_id(), page_id, created_at, now_ms(), markdown, board, editors.join(","), reason],
        )?;
        // Only the newest ones are kept.
        tx.execute(
            "DELETE FROM page_versions WHERE page_id = ?1 AND id NOT IN (
                 SELECT id FROM page_versions WHERE page_id = ?1 ORDER BY saved_at DESC LIMIT ?2)",
            params![page_id, MAX_VERSIONS],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn editor_names(db: &Connection, editors: &str) -> AppResult<Vec<String>> {
        let mut names = Vec::new();
        for id in editors.split(',').filter(|id| !id.is_empty()) {
            let name: Option<String> =
                db.query_row("SELECT display_name FROM users WHERE id = ?1", [id], |r| r.get(0)).optional()?;
            names.push(name.unwrap_or_else(|| "Former member".to_owned()));
        }
        Ok(names)
    }

    fn version_from(db: &Connection, row: &Row<'_>) -> AppResult<(PageVersion, String, Board)> {
        let markdown: String = row.get(2)?;
        let board: String = row.get(3)?;
        let board: Board = serde_json::from_str(&board).unwrap_or_default();
        let editors: String = row.get(4)?;
        let version = PageVersion {
            id: row.get(0)?,
            created_at: row.get(1)?,
            editors: Self::editor_names(db, &editors)?,
            chars: markdown.chars().count(),
            board_items: board.nodes.len() + board.edges.len() + board.strokes.len(),
            reason: row.get(5)?,
        };
        Ok((version, markdown, board))
    }

    /// A page's saved versions, newest first.
    pub fn versions(&self, page_id: &str) -> AppResult<Vec<PageVersion>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, created_at, markdown, board, editors, reason FROM page_versions
             WHERE page_id = ?1 ORDER BY saved_at DESC",
        )?;
        let mut rows = stmt.query([page_id])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(Self::version_from(&db, row)?.0);
        }
        Ok(out)
    }

    pub fn version(&self, page_id: &str, version_id: &str) -> AppResult<PageVersionDetail> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT id, created_at, markdown, board, editors, reason FROM page_versions
             WHERE page_id = ?1 AND id = ?2",
        )?;
        let mut rows = stmt.query([page_id, version_id])?;
        let row = rows.next()?.ok_or(AppError::NotFound("version"))?;
        let (version, markdown, board) = Self::version_from(&db, row)?;
        Ok(PageVersionDetail { version, markdown, board })
    }

    // ---- Search ----

    pub fn search(&self, org_id: &str, query: &str, limit: usize) -> AppResult<Vec<SearchHit>> {
        let Some(query) = Query::parse(query) else { return Ok(Vec::new()) };
        let mut search = Search::new(query, limit);
        let db = self.db();
        // Every page is read once and compared here: asking SQLite for each
        // word would fold every note again for each of them.
        let mut stmt = db.prepare(
            "SELECT p.id, p.title, p.updated_at, p.markdown,
                    coalesce((SELECT group_concat(n.text, char(10)) FROM board_nodes n
                              WHERE n.board_id = p.id AND n.text != ''), '')
             FROM pages p WHERE p.org_id = ?1 AND p.deleted_at IS NULL",
        )?;
        let mut rows = stmt.query([org_id])?;
        while let Some(row) = rows.next()? {
            let text = |ix| row.get_ref(ix).and_then(|value| Ok(value.as_str()?));
            search.offer(Candidate {
                id: text(0)?,
                title: text(1)?,
                updated_at: row.get(2)?,
                text: text(3)?,
                cards: text(4)?,
            });
        }
        Ok(search.finish())
    }
}

fn clean_title(title: &str) -> String {
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() { "Untitled".to_owned() } else { title }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clown_core::links::parse_links;

    fn setup() -> (Store, User, Org) {
        let store = Store::in_memory().unwrap();
        let user = store.create_user("ann", "Ann", "hash", true).unwrap();
        let org = store.create_org("Acme").unwrap();
        (store, user, org)
    }

    fn titles(pages: &[PageMeta]) -> Vec<&str> {
        let mut sorted: Vec<&PageMeta> = pages.iter().collect();
        sorted.sort_by(|a, b| a.position.partial_cmp(&b.position).unwrap());
        sorted.into_iter().map(|p| p.title.as_str()).collect()
    }

    #[test]
    fn files_count_as_used_by_notes_whiteboards_and_the_trash() {
        let (store, user, org) = setup();
        let blob = |name: &str| store.add_blob(&org.id, name, "image/png", 1, "sha", &user.id).unwrap();
        let (in_note, on_board, in_trash, unused) = (blob("a.png"), blob("b.png"), blob("c.png"), blob("d.png"));
        let page = |title: &str| store.create_page(&org.id, None, title, &user.id).unwrap();
        let (note, board_page, trashed) = (page("Note"), page("Board"), page("Old"));
        let md = format!("![a]({})", in_note.path());
        store.set_derived(&note.id, &md, &parse_links(&md), &Board::default()).unwrap();
        let card = BoardNode {
            id: "n1".into(),
            kind: NodeKind::Text,
            page_id: None,
            text: format!("![b]({})", on_board.path()),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 0.0,
            color: None,
            scale: 1.0,
        };
        let board = Board { nodes: vec![card], ..Default::default() };
        store.set_derived(&board_page.id, "", &[], &board).unwrap();
        let md = format!("![c]({})", in_trash.path());
        store.set_derived(&trashed.id, &md, &parse_links(&md), &Board::default()).unwrap();
        store.trash_page(&trashed.id).unwrap();

        let files = store.blobs(&org.id).unwrap();
        let find = |id: &str| files.iter().find(|f| f.id == id).unwrap();
        assert_eq!(find(&in_note.id).used_in[0].title, "Note");
        assert_eq!(find(&on_board.id).used_in[0].title, "Board");
        assert!(find(&in_trash.id).used_in.is_empty());
        assert_eq!(find(&in_trash.id).in_trash[0].title, "Old");
        assert!(!find(&in_trash.id).unused());
        assert!(find(&unused.id).unused());
    }

    #[test]
    fn ids_and_tokens() {
        assert_eq!(new_id().len(), 16);
        assert_ne!(new_id(), new_id());
        let (store, user, _) = setup();
        let (plain, info) = store.create_token(&user.id, "api", "agent").unwrap();
        assert!(plain.starts_with("cnp_"));
        assert_eq!(store.authenticate(&plain).unwrap().user.id, user.id);
        assert!(matches!(store.authenticate("nope"), Err(AppError::Unauthorized)));
        assert_eq!(store.list_api_tokens(&user.id).unwrap().len(), 1);
        store.delete_token(&user.id, &info.id).unwrap();
        assert!(store.authenticate(&plain).is_err());
        store.update_user(&user.id, None, None, None, Some(true)).unwrap();
        let (session, _) = store.create_token(&user.id, "session", "").unwrap();
        assert!(store.authenticate(&session).is_err(), "disabled users cannot sign in");
    }

    #[test]
    fn deleting_a_user_keeps_what_they_wrote() {
        let (store, admin, org) = setup();
        let bob = store.create_user("bob", "Bob", "hash", false).unwrap();
        store.add_member(&org.id, &bob.id, "owner").unwrap();
        store.link_github(&bob.id, 7, "bob-gh").unwrap();
        let (session, _) = store.create_token(&bob.id, "session", "").unwrap();
        let (key, _) = store.create_token(&bob.id, "api", "agent").unwrap();
        let page = store.create_page(&org.id, None, "Plan", &bob.id).unwrap();
        let file = store.add_blob(&org.id, "a.png", "image/png", 1, "sha", &bob.id).unwrap();
        let editors = std::slice::from_ref(&bob.id);
        store.save_version(&page.id, now_ms(), "Old text", &Board::default(), editors, "edit").unwrap();

        store.delete_user(&bob.id).unwrap();
        assert!(matches!(store.user(&bob.id), Err(AppError::NotFound(_))));
        assert!(store.authenticate(&session).is_err() && store.authenticate(&key).is_err());
        assert!(!store.org_members(&org.id).unwrap().iter().any(|m| m.user.id == bob.id));
        assert!(store.pages(&org.id).unwrap().iter().any(|p| p.id == page.id));
        assert_eq!(store.versions(&page.id).unwrap()[0].editors, vec!["Former member"]);
        let files = store.blobs(&org.id).unwrap();
        assert_eq!(files.iter().find(|f| f.id == file.id).unwrap().created_by, None);
        assert!(matches!(store.delete_user(&bob.id), Err(AppError::NotFound(_))));

        // The name and the GitHub account are free again, for someone who
        // gets none of the old account's access.
        let again = store.create_user("bob", "", "hash", false).unwrap();
        store.link_github(&again.id, 7, "bob-gh").unwrap();
        assert!(!store.can_access_org(&again, &org.id).unwrap());

        // The last administrator who can sign in stays; a disabled one does not count.
        let second = store.create_user("second", "", "hash", true).unwrap();
        store.update_user(&second.id, None, None, None, Some(true)).unwrap();
        assert!(store.delete_user(&admin.id).is_err());
        store.update_user(&second.id, None, None, None, Some(false)).unwrap();
        store.delete_user(&admin.id).unwrap();
        assert!(store.delete_user(&second.id).is_err());
    }

    #[test]
    fn a_limited_token_reaches_only_its_organizations() {
        // `setup`'s user is an administrator: one who can open everything.
        let (store, admin, acme) = setup();
        let other = store.create_org("Other").unwrap();

        // No organizations chosen: everything its owner can open.
        let (open, _) = store.create_token(&admin.id, "api", "open").unwrap();
        let session = store.authenticate(&open).unwrap();
        assert!(session.is_key && session.user.key_orgs.is_none());
        assert_eq!(store.orgs_for(&session.user).unwrap().len(), 2);

        let (plain, info) = store.create_token_for(&admin.id, "api", "acme only", std::slice::from_ref(&acme.id)).unwrap();
        let user = store.authenticate(&plain).unwrap().user;
        assert!(store.can_access_org(&user, &acme.id).unwrap());
        assert!(!store.can_access_org(&user, &other.id).unwrap());
        assert!(store.is_org_owner(&user, &acme.id).unwrap());
        assert!(!store.is_org_owner(&user, &other.id).unwrap());
        assert_eq!(store.orgs_for(&user).unwrap(), vec![acme.clone()]);
        assert_eq!(store.list_api_tokens(&admin.id).unwrap()[1].orgs, vec![acme.id.clone()]);

        // Changed to the other one, and back to all.
        store.set_token_orgs(&admin.id, &info.id, std::slice::from_ref(&other.id)).unwrap();
        let user = store.authenticate(&plain).unwrap().user;
        assert_eq!(store.orgs_for(&user).unwrap(), vec![other.clone()]);
        store.set_token_orgs(&admin.id, &info.id, &[]).unwrap();
        assert!(store.authenticate(&plain).unwrap().user.key_orgs.is_none());

        // Someone else's token, or a session, cannot be changed this way.
        let bob = store.create_user("bob", "", "hash", false).unwrap();
        assert!(store.set_token_orgs(&bob.id, &info.id, &[]).is_err());
        let (signed_in, _) = store.create_token(&admin.id, "session", "").unwrap();
        assert!(!store.authenticate(&signed_in).unwrap().is_key);
    }

    #[test]
    fn membership_controls_access() {
        let (store, admin, org) = setup();
        let bob = store.create_user("bob", "", "hash", false).unwrap();
        assert!(store.create_user("BOB", "", "hash", false).is_err(), "usernames are case-insensitive");
        assert!(store.can_access_org(&admin, &org.id).unwrap());
        assert!(!store.can_access_org(&bob, &org.id).unwrap());
        assert!(store.orgs_for(&bob).unwrap().is_empty());
        store.add_member(&org.id, &bob.id, "member").unwrap();
        assert!(store.can_access_org(&bob, &org.id).unwrap());
        assert_eq!(store.orgs_for(&bob).unwrap(), vec![org.clone()]);
        assert_eq!(store.org_members(&org.id).unwrap().len(), 1);
        store.remove_member(&org.id, &bob.id).unwrap();
        assert!(!store.can_access_org(&bob, &org.id).unwrap());
    }

    #[test]
    fn tree_moves_and_cycles() {
        let (store, user, org) = setup();
        let a = store.create_page(&org.id, None, "A", &user.id).unwrap();
        let b = store.create_page(&org.id, None, "B", &user.id).unwrap();
        let c = store.create_page(&org.id, None, "C", &user.id).unwrap();
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["A", "B", "C"]);

        store.move_page(&c.id, None, None, false).unwrap();
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["C", "A", "B"]);
        store.move_page(&c.id, None, Some(&a.id), false).unwrap();
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["A", "C", "B"]);
        store.move_page(&a.id, None, None, true).unwrap();
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["C", "B", "A"]);

        // Repeated inserts into the same gap stay ordered through renumbering.
        for _ in 0..80 {
            store.move_page(&a.id, None, Some(&c.id), false).unwrap();
            store.move_page(&b.id, None, Some(&c.id), false).unwrap();
        }
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["C", "B", "A"]);

        store.move_page(&b.id, Some(&a.id), None, true).unwrap();
        store.move_page(&c.id, Some(&b.id), None, true).unwrap();
        assert!(store.move_page(&a.id, Some(&c.id), None, true).is_err(), "no cycles");
        assert!(store.move_page(&a.id, Some(&a.id), None, true).is_err());
        let rel = store.relations(&store.page(&c.id).unwrap()).unwrap();
        assert_eq!(rel.ancestors.iter().map(|p| p.title.as_str()).collect::<Vec<_>>(), ["A", "B"]);
    }

    #[test]
    fn trash_and_restore_keep_the_subtree() {
        let (store, user, org) = setup();
        let a = store.create_page(&org.id, None, "A", &user.id).unwrap();
        let b = store.create_page(&org.id, Some(&a.id), "B", &user.id).unwrap();
        let c = store.create_page(&org.id, Some(&b.id), "C", &user.id).unwrap();
        store.trash_page(&b.id).unwrap();
        assert_eq!(titles(&store.pages(&org.id).unwrap()), ["A"]);
        assert!(store.page(&c.id).is_err());
        let trash = store.trash(&org.id).unwrap();
        assert_eq!(trash.len(), 1, "only the root of the deleted subtree is listed");
        assert_eq!(trash[0].id, b.id);
        store.restore_page(&b.id).unwrap();
        assert_eq!(store.pages(&org.id).unwrap().len(), 3);
        assert_eq!(store.page(&c.id).unwrap().parent_id.as_deref(), Some(b.id.as_str()));

        // Restoring under a parent that is still trashed lands at the top level.
        store.trash_page(&c.id).unwrap();
        store.trash_page(&a.id).unwrap();
        store.restore_page(&c.id).unwrap();
        assert_eq!(store.page(&c.id).unwrap().parent_id, None);
    }

    #[test]
    fn deleting_for_good_removes_a_page_and_what_was_trashed_with_it() {
        let (store, user, org) = setup();
        let other = store.create_org("Other").unwrap();
        let a = store.create_page(&org.id, None, "A", &user.id).unwrap();
        let b = store.create_page(&org.id, Some(&a.id), "B", &user.id).unwrap();
        let c = store.create_page(&org.id, Some(&b.id), "C", &user.id).unwrap();
        let old = store.create_page(&org.id, None, "Old", &user.id).unwrap();
        let elsewhere = store.create_page(&other.id, None, "Elsewhere", &user.id).unwrap();
        store.compact_doc(&b.id, b"doc").unwrap();
        store.create_share(&b.id, &user.id).unwrap();
        let stamp = |id: &str, at: i64| {
            store.db().execute("UPDATE pages SET deleted_at = ?2 WHERE id = ?1", params![id, at]).unwrap();
        };
        // C on its own first, then A with B; Old long ago.
        stamp(&c.id, 10);
        stamp(&a.id, 20);
        stamp(&b.id, 20);
        stamp(&old.id, 5);
        stamp(&elsewhere.id, 5);
        assert!(store.purge_page(&org.id).is_err(), "not a page");

        let mut gone = store.purge_page(&a.id).unwrap();
        gone.sort();
        let mut expected = vec![a.id.clone(), b.id.clone()];
        expected.sort();
        assert_eq!(gone, expected);
        let trash: Vec<String> = store.trash(&org.id).unwrap().into_iter().map(|t| t.title).collect();
        assert_eq!(trash, ["C", "Old"], "C was trashed on its own before");
        assert!(store.org_of_any_page(&b.id).is_err());
        let docs: i64 = store.db().query_row("SELECT count(*) FROM page_docs", [], |r| r.get(0)).unwrap();
        let shares: i64 = store.db().query_row("SELECT count(*) FROM shares", [], |r| r.get(0)).unwrap();
        assert_eq!((docs, shares), (0, 0));
        store.restore_page(&c.id).unwrap();
        assert_eq!(store.page(&c.id).unwrap().parent_id, None);

        // Old trash everywhere, then an organization's whole trash.
        assert_eq!(store.purge_trash(None, Some(8)).unwrap().len(), 2);
        assert!(store.org_of_any_page(&elsewhere.id).is_err());
        store.trash_page(&c.id).unwrap();
        assert_eq!(store.purge_trash(Some(&other.id), None).unwrap().len(), 0);
        assert_eq!(store.purge_trash(Some(&org.id), None).unwrap(), [c.id.as_str()]);
        assert!(store.trash(&org.id).unwrap().is_empty());
    }

    #[test]
    fn relations_from_links_and_boards() {
        let (store, user, org) = setup();
        let a = store.create_page(&org.id, None, "Alpha", &user.id).unwrap();
        let b = store.create_page(&org.id, None, "Beta", &user.id).unwrap();
        let c = store.create_page(&org.id, None, "Gamma", &user.id).unwrap();

        let md = format!("See [[beta]], [[Missing]] and [g](page:{}).", c.id);
        let changed = store.set_derived(&a.id, &md, &parse_links(&md), &Board::default()).unwrap().relations;
        assert!(changed);
        assert!(!store.set_derived(&a.id, &md, &parse_links(&md), &Board::default()).unwrap().relations);

        let rel = store.relations(&a).unwrap();
        let out: Vec<_> = rel
            .outgoing
            .iter()
            .map(|r| (r.page.as_ref().map(|p| p.title.as_str()), r.target_title.as_deref()))
            .collect();
        assert_eq!(out, [(Some("Beta"), None), (None, Some("Missing")), (Some("Gamma"), None)]);
        assert_eq!(store.relations(&b).unwrap().incoming[0].page.as_ref().unwrap().title, "Alpha");
        assert_eq!(store.pages_linking_to_title(&org.id, "BETA").unwrap(), vec![a.id.clone()]);

        // A dangling link resolves once a page with that title exists.
        let missing = store.create_page(&org.id, None, "Missing", &user.id).unwrap();
        assert_eq!(store.relations(&missing).unwrap().incoming.len(), 1);

        // A whiteboard on Gamma connecting Alpha -> Beta and Alpha -> a text note.
        let node = |id: &str, page: Option<&PageMeta>, text: &str| BoardNode {
            id: id.into(),
            kind: if page.is_some() { NodeKind::Page } else { NodeKind::Text },
            page_id: page.map(|p| p.id.clone()),
            text: text.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            color: None,
            scale: 1.0,
        };
        let board = Board {
            nodes: vec![node("n1", Some(&a), ""), node("n2", Some(&b), ""), node("n3", None, "open question")],
            edges: vec![
                BoardEdge { id: "e1".into(), from: "n1".into(), to: "n2".into(), label: "blocks".into(), ..Default::default() },
                BoardEdge { id: "e2".into(), from: "n1".into(), to: "n3".into(), label: String::new(), ..Default::default() },
            ],
            strokes: Vec::new(),
        };
        assert!(store.set_derived(&c.id, "", &[], &board).unwrap().relations);

        let rel = store.relations(&a).unwrap();
        let edge = rel.outgoing.iter().find(|r| r.kind == LinkKind::BoardEdge && r.page.is_some()).unwrap();
        assert_eq!(edge.page.as_ref().unwrap().title, "Beta");
        assert_eq!(edge.label.as_deref(), Some("blocks"));
        assert_eq!(edge.board.as_ref().unwrap().title, "Gamma");
        assert!(rel.outgoing.iter().any(|r| r.target_title.as_deref() == Some("open question")));
        assert!(rel.incoming.iter().any(|r| r.kind == LinkKind::BoardCard && r.page.as_ref().unwrap().title == "Gamma"));
        let rel_b = store.relations(&b).unwrap();
        assert!(rel_b.incoming.iter().any(|r| r.kind == LinkKind::BoardEdge && r.label.as_deref() == Some("blocks")));

        let graph = store.graph(&org.id).unwrap();
        assert_eq!(graph.pages.len(), 4);
        let kinds = |k: &str| graph.edges.iter().filter(|e| e.kind == k).count();
        assert_eq!((kinds("wikilink"), kinds("board_edge"), kinds("board_card")), (3, 1, 2));
    }

    #[test]
    fn public_links_follow_their_page() {
        let (store, admin, org) = setup();
        let page = store.create_page(&org.id, None, "Handbook", &admin.id).unwrap();
        assert_eq!(store.share_of(&page.id).unwrap(), None);
        let token = store.create_share(&page.id, &admin.id).unwrap();
        // Asking again gives the same link instead of a second one.
        assert_eq!(store.create_share(&page.id, &admin.id).unwrap(), token);
        assert_eq!(store.shared_root(&token).unwrap().id, page.id);
        assert_eq!(store.shared_pages(&org.id).unwrap(), vec![page.id.clone()]);
        assert!(store.shared_root("cnl_unknown").is_err());
        // A deleted page is not served; restoring it revives the link.
        store.trash_page(&page.id).unwrap();
        assert!(store.shared_root(&token).is_err());
        store.restore_page(&page.id).unwrap();
        assert_eq!(store.shared_root(&token).unwrap().id, page.id);
        store.delete_share(&page.id).unwrap();
        assert!(store.shared_root(&token).is_err());
    }

    #[test]
    fn search_folds_case_in_any_script() {
        let (store, user, org) = setup();
        let a = store.create_page(&org.id, None, "Roadmap", &user.id).unwrap();
        let b = store.create_page(&org.id, None, "Заметки", &user.id).unwrap();
        store.set_derived(&a.id, "Ship the Whiteboard in Q3", &[], &Board::default()).unwrap();
        store.set_derived(&b.id, "Про ДОСКУ и связи", &[], &Board::default()).unwrap();
        assert_eq!(store.search(&org.id, "whiteboard", 10).unwrap()[0].page.id, a.id);
        let hits = store.search(&org.id, "доску", 10).unwrap();
        assert_eq!(hits[0].page.id, b.id);
        assert!(hits[0].snippet.contains("ДОСКУ"));
        assert_eq!(store.search(&org.id, "ЗАМЕТ", 10).unwrap().len(), 1);
        assert!(store.search(&org.id, "  ", 10).unwrap().is_empty());
    }

    #[test]
    fn search_finds_words_in_any_order_and_on_cards() {
        let (store, user, org) = setup();
        let page = |title: &str| store.create_page(&org.id, None, title, &user.id).unwrap();
        let (a, b, c) = (page("Plan for the release"), page("Other"), page("Third"));
        let card = |id: &str, text: &str| BoardNode {
            id: id.into(),
            kind: NodeKind::Text,
            page_id: None,
            text: text.into(),
            x: 0.0,
            y: 0.0,
            w: 1.0,
            h: 1.0,
            color: None,
            scale: 1.0,
        };
        let board = Board { nodes: vec![card("n1", "RELEASE in May"), card("n2", "a plan")], ..Default::default() };
        store.set_derived(&b.id, "Nothing here", &[], &board).unwrap();
        store.set_derived(&c.id, "A plan. A release.", &[], &Board::default()).unwrap();
        let ids = |query: &str| -> Vec<Id> {
            store.search(&org.id, query, 10).unwrap().into_iter().map(|hit| hit.page.id).collect()
        };
        assert_eq!(ids("release plan").len(), 3);
        assert_eq!(ids("release plan")[0], a.id, "words in the title come first");
        assert_eq!(ids("may"), [b.id.clone()]);
        assert_eq!(store.search(&org.id, "may", 10).unwrap()[0].snippet, "RELEASE in May a plan");
        assert_eq!(ids("\"a plan. a\""), [c.id.clone()]);
        // Pages in the trash are left out.
        store.trash_page(&b.id).unwrap();
        assert!(ids("may").is_empty());
    }

    #[test]
    fn documents_persist_and_compact() {
        let (store, user, org) = setup();
        let page = store.create_page(&org.id, None, "Doc", &user.id).unwrap();
        store.append_update(&page.id, b"one").unwrap();
        store.append_update(&page.id, b"two").unwrap();
        let (snapshot, updates) = store.load_doc(&page.id).unwrap();
        assert!(snapshot.is_empty());
        assert_eq!(updates, vec![b"one".to_vec(), b"two".to_vec()]);
        store.compact_doc(&page.id, b"snap").unwrap();
        assert_eq!(store.load_doc(&page.id).unwrap(), (b"snap".to_vec(), vec![]));
    }
}
