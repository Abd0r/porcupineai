//! SQLite-backed session store.
//!
//! A [`SessionStore`] owns a single `rusqlite::Connection` behind a mutex, so
//! it is `Send + Sync` and can be shared via `Arc` between the agent runtime,
//! TUI and server. Every multi-row mutation runs inside a transaction.

use crate::error::{map_sqlite, unknown_entry, unknown_session};
use crate::migrations;
use crate::records::{
    encode_kind, entry_from_row, query_optional_session, session_from_row, ENTRY_COLUMNS,
    SESSION_COLUMNS,
};
use crate::timestamp::now_iso;
use crate::{Result, SessionStoreOptions};
use porcupine_core::{
    Message, PlanRecord, PorcupineError, SessionEntry, SessionEntryKind, SessionInfo,
};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

/// One full-text BM25 match returned by [`SessionStore::search_fts`].
#[derive(Debug, Clone, PartialEq)]
pub struct FtsSearchHit {
    pub session_id: String,
    pub title: Option<String>,
    pub kind: String,
    pub created_at: String,
    pub snippet: String,
    pub bm25_rank: f64,
}

/// Thread-safe handle to the session database.
pub struct SessionStore {
    // `Connection` is `Send` but not `Sync`; the mutex provides `Sync` and
    // serializes access from the agent runtime, TUI and server.
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("schema_version", &self.schema_version().ok())
            .finish()
    }
}

impl SessionStore {
    /// Open (creating parent directories and the file if needed) the SQLite
    /// database at `path`. Foreign keys are enabled and WAL mode is requested
    /// for file-backed databases.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    PorcupineError::Storage(format!("create parent dir {}: {e}", parent.display()))
                })?;
            }
        }
        let mut conn = Connection::open(path).map_err(map_sqlite)?;
        configure(&mut conn, true)?;
        migrations::apply(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open an in-memory database (used by tests and `--no-session`-style
    /// ephemeral runs). Schema migrations are applied immediately.
    pub fn open_in_memory() -> Result<Self> {
        let mut conn = Connection::open_in_memory().map_err(map_sqlite)?;
        configure(&mut conn, false)?;
        migrations::apply(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open a store using explicit options.
    pub fn open_with_options(path: &Path, options: SessionStoreOptions) -> Result<Self> {
        let store = Self::open(path)?;
        if let Some(timeout) = options.busy_timeout {
            let conn = store.lock();
            conn.busy_timeout(timeout).map_err(map_sqlite)?;
        }
        Ok(store)
    }

    /// Open an in-memory store using explicit options.
    pub fn open_in_memory_with_options(options: SessionStoreOptions) -> Result<Self> {
        let store = Self::open_in_memory()?;
        if let Some(timeout) = options.busy_timeout {
            let conn = store.lock();
            conn.busy_timeout(timeout).map_err(map_sqlite)?;
        }
        Ok(store)
    }

    /// Schema version currently applied to the database.
    pub fn schema_version(&self) -> Result<u32> {
        migrations::read_version(&self.lock())
    }

    /// Count of sessions in the store.
    pub fn session_count(&self) -> Result<u64> {
        let conn = self.lock();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM sessions", [], |r| r.get(0))
            .map_err(map_sqlite)?;
        Ok(count.max(0) as u64)
    }

    /// Count of entries stored for a session (across all branches).
    pub fn entry_count(&self, session_id: &str) -> Result<u64> {
        let conn = self.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_entries WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .map_err(map_sqlite)?;
        Ok(count.max(0) as u64)
    }

    // ----------------------------------------------------------------------
    // Sessions
    // ----------------------------------------------------------------------

    /// Create a session with a freshly generated UUID id.
    pub fn create_session(
        &self,
        title: Option<&str>,
        cwd: &str,
        model: Option<&str>,
    ) -> Result<SessionInfo> {
        let id = uuid::Uuid::new_v4().to_string();
        self.create_session_with_id(&id, title, cwd, model)
    }

    /// Create a session with a caller-supplied id. Fails if the id already
    /// exists (no silent overwrite).
    pub fn create_session_with_id(
        &self,
        id: &str,
        title: Option<&str>,
        cwd: &str,
        model: Option<&str>,
    ) -> Result<SessionInfo> {
        if id.trim().is_empty() {
            return Err(PorcupineError::Session(
                "session id must not be empty".to_string(),
            ));
        }
        let now = now_iso();
        {
            let conn = self.lock();
            if query_optional_session(
                &conn,
                &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
                &[&id],
            )?
            .is_some()
            {
                return Err(PorcupineError::Session(format!(
                    "session already exists: {id}"
                )));
            }
            conn.execute(
                "INSERT INTO sessions (id, title, cwd, model, created_at, updated_at, \
                 head_entry_id, parent_session_id, branch_point_entry_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, NULL, NULL)",
                params![id, title, cwd, model, now],
            )
            .map_err(map_sqlite)?;
        }
        self.require_session(id)
    }

    /// Fetch a session, or `None` when the id is unknown.
    pub fn get_session(&self, id: &str) -> Result<Option<SessionInfo>> {
        let conn = self.lock();
        query_optional_session(
            &conn,
            &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
            &[&id],
        )
    }

    /// Fetch a session, erroring with `PorcupineError::Session` when unknown.
    pub fn require_session(&self, id: &str) -> Result<SessionInfo> {
        self.get_session(id)?.ok_or_else(|| unknown_session(id))
    }

    /// All sessions, most recently updated first (ties broken by id for a
    /// deterministic total order).
    pub fn list_sessions(&self) -> Result<Vec<SessionInfo>> {
        let conn = self.lock();
        let sql = format!(
            "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY updated_at DESC, created_at DESC, id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
        let rows = stmt
            .query_map([], session_from_row)
            .map_err(map_sqlite)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        Ok(rows)
    }

    /// Most recently updated session, if any.
    pub fn latest_session(&self) -> Result<Option<SessionInfo>> {
        let conn = self.lock();
        query_optional_session(
            &conn,
            &format!(
                "SELECT {SESSION_COLUMNS} FROM sessions ORDER BY updated_at DESC, created_at DESC, id ASC LIMIT 1"
            ),
            &[],
        )
    }

    /// Update the model label of a session and bump `updated_at`.
    pub fn update_session_model(&self, id: &str, model: &str) -> Result<()> {
        self.touch_session(id, "model", model)
    }

    /// Update the title of a session and bump `updated_at`.
    pub fn update_session_title(&self, id: &str, title: &str) -> Result<()> {
        self.touch_session(id, "title", title)
    }

    /// Delete a session and (via `ON DELETE CASCADE`) all of its entries.
    /// Returns an error when the session does not exist.
    pub fn delete_session(&self, id: &str) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        let changed = tx
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(map_sqlite)?;
        if changed == 0 {
            return Err(unknown_session(id));
        }
        // Explicit cleanup keeps the cascade guarantee even on connections
        // where `PRAGMA foreign_keys` was turned off by a caller.
        tx.execute(
            "DELETE FROM session_entries WHERE session_id = ?1",
            params![id],
        )
        .map_err(map_sqlite)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(())
    }

    /// Delete every session that contains zero `message` entries, optionally
    /// preserving `keep_id` (e.g. the currently open live session). Returns the
    /// number of empty sessions deleted.
    pub fn prune_empty_sessions(&self, keep_id: Option<&str>) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        let deleted = match keep_id {
            Some(keep) => tx
                .execute(
                    "DELETE FROM sessions \
                     WHERE id != ?1 \
                       AND NOT EXISTS ( \
                         SELECT 1 FROM session_entries \
                         WHERE session_entries.session_id = sessions.id \
                           AND session_entries.kind = 'message' \
                       )",
                    params![keep],
                )
                .map_err(map_sqlite)?,
            None => tx
                .execute(
                    "DELETE FROM sessions \
                     WHERE NOT EXISTS ( \
                       SELECT 1 FROM session_entries \
                       WHERE session_entries.session_id = sessions.id \
                         AND session_entries.kind = 'message' \
                     )",
                    [],
                )
                .map_err(map_sqlite)?,
        };
        if deleted > 0 {
            tx.execute(
                "DELETE FROM session_entries WHERE session_id NOT IN (SELECT id FROM sessions)",
                [],
            )
            .map_err(map_sqlite)?;
        }
        tx.commit().map_err(map_sqlite)?;
        Ok(deleted)
    }

    // ----------------------------------------------------------------------
    // Entries: append
    // ----------------------------------------------------------------------

    /// Append an entry with an explicit parent. `parent_id == None` creates a
    /// new root node. The session head is moved to the new entry and
    /// `updated_at` is bumped.
    ///
    /// Validation: the parent (when given) must exist and belong to the same
    /// session, and cannot be the new entry itself (an id that cannot have
    /// been allocated yet — `next_rowid` check). Cross-session parents and
    /// dangling parents are rejected with `PorcupineError::Session`, leaving
    /// the database untouched.
    pub fn append_entry(
        &self,
        session_id: &str,
        parent_id: Option<i64>,
        kind: SessionEntryKind,
    ) -> Result<SessionEntry> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        require_session_tx(&tx, session_id)?;
        if let Some(parent) = parent_id {
            if parent <= 0 {
                return Err(PorcupineError::Session(format!(
                    "invalid parent entry id {parent} for session {session_id}"
                )));
            }
            ensure_parent_in_session(&tx, session_id, parent)?;
            // Reject a parent that would close a cycle: an id at or beyond the
            // next rowid has never been created, so it cannot be a valid
            // ancestor. (Real cycles are additionally caught by `path_to_conn`.)
            let next_id: i64 = tx
                .query_row(
                    "SELECT COALESCE(MAX(id), 0) + 1 FROM session_entries WHERE session_id = ?1",
                    params![session_id],
                    |r| r.get(0),
                )
                .map_err(map_sqlite)?;
            if parent >= next_id {
                return Err(PorcupineError::Session(format!(
                    "parent entry {parent} is not a valid ancestor in session {session_id}"
                )));
            }
        }
        let entry = insert_entry_tx(&tx, session_id, parent_id, &kind)?;
        set_head_tx(&tx, session_id, Some(entry.id))?;
        tx.commit().map_err(map_sqlite)?;
        Ok(entry)
    }

    /// Append a message as a child of the current head.
    pub fn append_message(&self, session_id: &str, message: &Message) -> Result<SessionEntry> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        require_session_tx(&tx, session_id)?;
        let head = head_tx(&tx, session_id)?;
        let kind = SessionEntryKind::Message {
            message: message.clone(),
        };
        let entry = insert_entry_tx(&tx, session_id, head, &kind)?;
        set_head_tx(&tx, session_id, Some(entry.id))?;
        tx.commit().map_err(map_sqlite)?;
        Ok(entry)
    }

    /// Append a message as a child of `parent_id`, which must already belong
    /// to the session (`None` creates a new root). The head moves to the new
    /// entry — this is how a branch is resumed after divergence.
    pub fn append_message_at(
        &self,
        session_id: &str,
        parent_id: Option<i64>,
        message: &Message,
    ) -> Result<SessionEntry> {
        self.append_entry(
            session_id,
            parent_id,
            SessionEntryKind::Message {
                message: message.clone(),
            },
        )
    }

    /// Append a plan snapshot as a child of the current head.
    pub fn append_plan(&self, session_id: &str, plan: &PlanRecord) -> Result<SessionEntry> {
        self.append_at_head(session_id, SessionEntryKind::Plan { plan: plan.clone() })
    }

    /// Append a compaction record as a child of the current head.
    pub fn append_compaction(
        &self,
        session_id: &str,
        summary: &str,
        through_entry_id: Option<i64>,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
    ) -> Result<SessionEntry> {
        self.append_at_head(
            session_id,
            SessionEntryKind::Compaction {
                summary: summary.to_string(),
                through_entry_id,
                tokens_before,
                tokens_after,
            },
        )
    }

    /// Append a custom key/value entry as a child of the current head.
    pub fn append_custom(
        &self,
        session_id: &str,
        name: &str,
        value: &serde_json::Value,
    ) -> Result<SessionEntry> {
        self.append_at_head(
            session_id,
            SessionEntryKind::Custom {
                name: name.to_string(),
                value: value.clone(),
            },
        )
    }

    // ----------------------------------------------------------------------
    // Entries: read
    // ----------------------------------------------------------------------

    /// Entries along the linear path from the root to the current head
    /// (root first, head last).
    pub fn entries(&self, session_id: &str) -> Result<Vec<SessionEntry>> {
        let conn = self.lock();
        require_session_conn(&conn, session_id)?;
        let head = head_conn(&conn, session_id)?;
        match head {
            Some(head) => path_to_conn(&conn, session_id, head),
            None => Ok(Vec::new()),
        }
    }

    /// Every entry row for the session, ordered by id (all branches).
    pub fn entries_all(&self, session_id: &str) -> Result<Vec<SessionEntry>> {
        let conn = self.lock();
        require_session_conn(&conn, session_id)?;
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM session_entries WHERE session_id = ?1 ORDER BY id ASC"
        );
        let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
        let rows = stmt
            .query_map(params![session_id], entry_from_row)
            .map_err(map_sqlite)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(map_sqlite)?;
        Ok(rows)
    }

    /// Path from the root to `entry_id` inclusive. Errors when the entry does
    /// not exist in `session_id` (including cross-session ids).
    pub fn path_to(&self, session_id: &str, entry_id: i64) -> Result<Vec<SessionEntry>> {
        let conn = self.lock();
        require_session_conn(&conn, session_id)?;
        path_to_conn(&conn, session_id, entry_id)
    }

    /// Current head entry id, or `None` for an empty session.
    pub fn head(&self, session_id: &str) -> Result<Option<i64>> {
        let conn = self.lock();
        require_session_conn(&conn, session_id)?;
        head_conn(&conn, session_id)
    }

    /// Move the head pointer to an existing entry of the session (resume a
    /// branch). Errors when the entry is not part of the session.
    pub fn set_head(&self, session_id: &str, entry_id: i64) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        require_session_tx(&tx, session_id)?;
        let belongs: Option<i64> = tx
            .query_row(
                "SELECT id FROM session_entries WHERE id = ?1 AND session_id = ?2",
                params![entry_id, session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(map_sqlite)?;
        if belongs.is_none() {
            return Err(unknown_entry(session_id, entry_id));
        }
        set_head_tx(&tx, session_id, Some(entry_id))?;
        tx.commit().map_err(map_sqlite)?;
        Ok(())
    }

    /// Full-text BM25 search across all stored session entries using SQLite FTS5.
    pub fn search_fts(&self, query: &str, limit: usize) -> Result<Vec<FtsSearchHit>> {
        let terms: Vec<String> = query
            .split_whitespace()
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
            .collect();
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let fts_query = terms.join(" AND ");
        let limit = limit.clamp(1, 100) as i64;
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT e.session_id, s.title, e.kind, e.created_at,
                        snippet(session_entries_fts, 2, '[', ']', '…', 24),
                        bm25(session_entries_fts)
                 FROM session_entries_fts
                 JOIN session_entries e ON e.id = session_entries_fts.rowid
                 LEFT JOIN sessions s ON s.id = e.session_id
                 WHERE session_entries_fts MATCH ?1
                 ORDER BY bm25(session_entries_fts), e.created_at DESC
                 LIMIT ?2",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map(params![fts_query, limit], |row| {
                Ok(FtsSearchHit {
                    session_id: row.get(0)?,
                    title: row.get(1)?,
                    kind: row.get(2)?,
                    created_at: row.get(3)?,
                    snippet: row.get(4)?,
                    bm25_rank: row.get(5)?,
                })
            })
            .map_err(map_sqlite)?;
        let mut hits = Vec::new();
        for row in rows {
            hits.push(row.map_err(map_sqlite)?);
        }
        Ok(hits)
    }

    /// Return a compact preview of the first user message in `session_id`
    /// without deserializing the entire session transcript.
    pub fn first_user_preview(&self, session_id: &str, max_chars: usize) -> Result<Option<String>> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare(
                "SELECT payload FROM session_entries
                 WHERE session_id = ?1 AND kind = 'message'
                 ORDER BY id ASC
                 LIMIT 8",
            )
            .map_err(map_sqlite)?;
        let rows = stmt
            .query_map(params![session_id], |row| row.get::<_, String>(0))
            .map_err(map_sqlite)?;
        for row in rows {
            let raw = row.map_err(map_sqlite)?;
            if let Ok(msg) = serde_json::from_str::<Message>(&raw) {
                if msg.role == porcupine_core::Role::User {
                    let trimmed = msg.text().trim().replace('\n', " ");
                    if !trimmed.is_empty() {
                        let out: String = trimmed.chars().take(max_chars).collect();
                        return Ok(Some(out));
                    }
                }
            }
        }
        Ok(None)
    }

    /// `Message` entries along the head path, in order.
    pub fn messages(&self, session_id: &str) -> Result<Vec<Message>> {
        let entries = self.entries(session_id)?;
        Ok(entries
            .into_iter()
            .filter_map(|e| match e.kind {
                SessionEntryKind::Message { message } => Some(message),
                _ => None,
            })
            .collect())
    }

    /// Last `Plan` entry along the head path.
    pub fn latest_plan(&self, session_id: &str) -> Result<Option<PlanRecord>> {
        let entries = self.entries(session_id)?;
        Ok(entries.into_iter().rev().find_map(|e| match e.kind {
            SessionEntryKind::Plan { plan } => Some(plan),
            _ => None,
        }))
    }

    /// Alias of [`SessionStore::latest_plan`] kept for symmetry with the
    /// agent runtime startup path.
    pub fn restore_latest_plan(&self, session_id: &str) -> Result<Option<PlanRecord>> {
        self.latest_plan(session_id)
    }

    // ----------------------------------------------------------------------
    // Fork / branch
    // ----------------------------------------------------------------------

    /// Copy the path `root..=from_entry_id` (default: current head) into a
    /// brand-new session. The source session and its entries are untouched.
    ///
    /// The new session records `parent_session_id` (the source session) and
    /// `branch_point_entry_id` (the source entry the copy started from), its
    /// head is the copied last entry, and entry ids/parent links are remapped
    /// to fresh rows. The whole copy runs in one transaction.
    pub fn fork_session(
        &self,
        session_id: &str,
        from_entry_id: Option<i64>,
        title: Option<&str>,
    ) -> Result<SessionInfo> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;

        let source = require_session_tx(&tx, session_id)?;
        let from_id = match from_entry_id {
            Some(id) => id,
            None => head_tx(&tx, session_id)?.ok_or_else(|| {
                PorcupineError::Session(format!("session {session_id} has no entries to fork"))
            })?,
        };
        // Resolves and validates `from_id` belongs to the source session.
        let path = path_to_tx(&tx, session_id, from_id)?;

        let new_id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let new_title = title.map(|t| t.to_string());
        tx.execute(
            "INSERT INTO sessions (id, title, cwd, model, created_at, updated_at, \
             head_entry_id, parent_session_id, branch_point_entry_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, ?6, ?7)",
            params![
                new_id,
                new_title,
                source.cwd,
                source.model,
                now,
                source.id,
                from_id
            ],
        )
        .map_err(map_sqlite)?;

        let mut remap: HashMap<i64, i64> = HashMap::with_capacity(path.len());
        let mut last_new_id: Option<i64> = None;
        for entry in &path {
            let mapped_parent = match entry.parent_id {
                Some(p) => Some(*remap.get(&p).ok_or_else(|| {
                    PorcupineError::Storage(format!(
                        "fork of {session_id}: parent {p} missing from copied path"
                    ))
                })?),
                None => None,
            };
            // `insert_entry_at` keeps the source timestamps so the copied
            // history is faithful; only ids/parents are remapped.
            let new_row_id = insert_entry_row_tx(
                &tx,
                &new_id,
                mapped_parent,
                &entry.kind,
                entry.token_estimate,
                &crate::timestamp::format_ts(entry.created_at),
            )?;
            remap.insert(entry.id, new_row_id);
            last_new_id = Some(new_row_id);
        }
        set_head_tx(&tx, &new_id, last_new_id)?;
        tx.commit().map_err(map_sqlite)?;
        drop(conn);
        self.require_session(&new_id)
    }

    /// Alias of [`SessionStore::fork_session`].
    pub fn branch_session(
        &self,
        session_id: &str,
        from_entry_id: Option<i64>,
        title: Option<&str>,
    ) -> Result<SessionInfo> {
        self.fork_session(session_id, from_entry_id, title)
    }

    // ----------------------------------------------------------------------
    // Internals
    // ----------------------------------------------------------------------

    /// Shared connection guard, also used by the sibling modules
    /// (`branch.rs`) that extend the store API.
    pub(crate) fn lock(&self) -> MutexGuard<'_, Connection> {
        // A poisoned mutex means a previous caller panicked while holding the
        // lock; the connection is still usable for SQLite, so recover it.
        self.conn.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn touch_session(&self, id: &str, column: &str, value: &str) -> Result<()> {
        // `column` is one of the two literals below, never user input.
        let sql = match column {
            "model" => "UPDATE sessions SET model = ?2, updated_at = ?3 WHERE id = ?1",
            "title" => "UPDATE sessions SET title = ?2, updated_at = ?3 WHERE id = ?1",
            other => {
                return Err(PorcupineError::Storage(format!(
                    "unsupported session column: {other}"
                )))
            }
        };
        let conn = self.lock();
        let changed = conn
            .execute(sql, params![id, value, now_iso()])
            .map_err(map_sqlite)?;
        if changed == 0 {
            return Err(unknown_session(id));
        }
        Ok(())
    }

    fn append_at_head(&self, session_id: &str, kind: SessionEntryKind) -> Result<SessionEntry> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        require_session_tx(&tx, session_id)?;
        let head = head_tx(&tx, session_id)?;
        let entry = insert_entry_tx(&tx, session_id, head, &kind)?;
        set_head_tx(&tx, session_id, Some(entry.id))?;
        tx.commit().map_err(map_sqlite)?;
        Ok(entry)
    }
}

// --------------------------------------------------------------------------
// Connection setup
// --------------------------------------------------------------------------

fn configure(conn: &mut Connection, file_backed: bool) -> Result<()> {
    conn.execute_batch("PRAGMA foreign_keys = ON;")
        .map_err(map_sqlite)?;
    if file_backed {
        // WAL lets readers proceed while a writer holds the write lock; for
        // in-memory databases the pragma is a harmless no-op but we skip it.
        let _mode: String = conn
            .query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))
            .map_err(map_sqlite)?;
        conn.execute_batch("PRAGMA synchronous = NORMAL;")
            .map_err(map_sqlite)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(map_sqlite)?;
    }
    Ok(())
}

// --------------------------------------------------------------------------
// Transaction helpers (operate on a borrowed Connection / Transaction)
// --------------------------------------------------------------------------

fn require_session_conn(conn: &Connection, session_id: &str) -> Result<SessionInfo> {
    query_optional_session(
        conn,
        &format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1"),
        &[&session_id],
    )?
    .ok_or_else(|| unknown_session(session_id))
}

fn require_session_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> Result<SessionInfo> {
    require_session_conn(tx, session_id)
}

fn head_conn(conn: &Connection, session_id: &str) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT head_entry_id FROM sessions WHERE id = ?1",
        params![session_id],
        |r| r.get::<_, Option<i64>>(0),
    )
    .optional()
    .map_err(map_sqlite)?
    .ok_or_else(|| unknown_session(session_id))
}

fn head_tx(tx: &rusqlite::Transaction<'_>, session_id: &str) -> Result<Option<i64>> {
    head_conn(tx, session_id)
}

fn set_head_tx(tx: &rusqlite::Transaction<'_>, session_id: &str, head: Option<i64>) -> Result<()> {
    let changed = tx
        .execute(
            "UPDATE sessions SET head_entry_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![session_id, head, now_iso()],
        )
        .map_err(map_sqlite)?;
    if changed == 0 {
        return Err(unknown_session(session_id));
    }
    Ok(())
}

/// Reject a parent id that does not exist in the session. A parent in another
/// session would create a cross-session edge and a self-parent is impossible
/// for a fresh row, but both are checked explicitly.
fn ensure_parent_in_session(conn: &Connection, session_id: &str, parent_id: i64) -> Result<()> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT id FROM session_entries WHERE id = ?1 AND session_id = ?2",
            params![parent_id, session_id],
            |r| r.get(0),
        )
        .optional()
        .map_err(map_sqlite)?;
    if found.is_none() {
        return Err(PorcupineError::Session(format!(
            "parent entry {parent_id} does not belong to session {session_id}"
        )));
    }
    Ok(())
}

fn insert_entry_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    parent_id: Option<i64>,
    kind: &SessionEntryKind,
) -> Result<SessionEntry> {
    let created_at = now_iso();
    let token_estimate = estimate_tokens(kind);
    let id = insert_entry_row_tx(tx, session_id, parent_id, kind, token_estimate, &created_at)?;
    Ok(SessionEntry {
        id,
        session_id: session_id.to_string(),
        parent_id,
        kind: kind.clone(),
        created_at: crate::timestamp::parse_ts(&created_at)?,
        token_estimate,
    })
}

#[allow(clippy::too_many_arguments)]
fn insert_entry_row_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    parent_id: Option<i64>,
    kind: &SessionEntryKind,
    token_estimate: Option<u64>,
    created_at: &str,
) -> Result<i64> {
    let (tag, payload) = encode_kind(kind)?;
    tx.execute(
        "INSERT INTO session_entries (session_id, parent_id, kind, payload, token_estimate, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            session_id,
            parent_id,
            tag,
            payload,
            token_estimate.map(|v| v as i64),
            created_at
        ],
    )
    .map_err(map_sqlite)?;
    Ok(tx.last_insert_rowid())
}

/// Walk `parent_id` links from `entry_id` to the root, returning the path in
/// root-first order. Verifies the entry belongs to the session and rejects
/// cycles or dangling parents instead of looping forever.
fn path_to_conn(conn: &Connection, session_id: &str, entry_id: i64) -> Result<Vec<SessionEntry>> {
    let by_id: HashMap<i64, SessionEntry> = load_session_entries_conn(conn, session_id)?
        .into_iter()
        .map(|e| (e.id, e))
        .collect();
    let mut current = Some(entry_id);
    let mut path: Vec<SessionEntry> = Vec::new();
    let mut seen: HashSet<i64> = HashSet::new();
    while let Some(id) = current {
        if !seen.insert(id) {
            return Err(PorcupineError::Storage(format!(
                "cycle detected in session {session_id} at entry {id}"
            )));
        }
        let entry = by_id
            .get(&id)
            .ok_or_else(|| unknown_entry(session_id, id))?
            .clone();
        current = entry.parent_id;
        path.push(entry);
    }
    path.reverse();
    Ok(path)
}

fn path_to_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    entry_id: i64,
) -> Result<Vec<SessionEntry>> {
    // `Transaction` derefs to `Connection`.
    let conn: &Connection = tx;
    path_to_conn(conn, session_id, entry_id)
}

/// Load every entry of the session with the standard column order.
fn load_session_entries_conn(conn: &Connection, session_id: &str) -> Result<Vec<SessionEntry>> {
    let mut rows = Vec::new();
    let sql = format!(
        "SELECT {ENTRY_COLUMNS} FROM session_entries WHERE session_id = ?1 ORDER BY id ASC"
    );
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let mapped = stmt
        .query_map(params![session_id], entry_from_row)
        .map_err(map_sqlite)?;
    for row in mapped {
        rows.push(row.map_err(map_sqlite)?);
    }
    Ok(rows)
}

/// Rough token estimate for non-message entries; messages are ~chars/4 of
/// their serialized form, matching the agent compaction estimate.
fn estimate_tokens(kind: &SessionEntryKind) -> Option<u64> {
    let chars = match kind {
        SessionEntryKind::Message { message } => message.byte_len() as u64,
        SessionEntryKind::Plan { plan } => plan.render_text().len() as u64,
        SessionEntryKind::Compaction { summary, .. } => summary.len() as u64,
        SessionEntryKind::Custom { .. } => return None,
    };
    Some(chars.div_ceil(4))
}

#[cfg(test)]
mod prune_tests {
    use super::*;
    use porcupine_core::Message;

    #[test]
    fn prune_empty_sessions_deletes_zero_message_sessions_and_preserves_kept_or_nonempty() {
        let store = SessionStore::open_in_memory().unwrap();
        let empty1 = store.create_session(None, "/tmp", None).unwrap();
        let empty2 = store.create_session(None, "/tmp", None).unwrap();
        let nonempty = store.create_session(None, "/tmp", None).unwrap();
        store
            .append_message(&nonempty.id, &Message::user("hello"))
            .unwrap();

        // Keeping `empty2` deletes only `empty1`.
        let deleted = store.prune_empty_sessions(Some(&empty2.id)).unwrap();
        assert_eq!(deleted, 1);
        let ids: Vec<String> = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert!(!ids.contains(&empty1.id));
        assert!(ids.contains(&empty2.id));
        assert!(ids.contains(&nonempty.id));

        // Pruning with `None` (on exit) removes `empty2` too while keeping `nonempty`.
        let deleted2 = store.prune_empty_sessions(None).unwrap();
        assert_eq!(deleted2, 1);
        let ids2: Vec<String> = store
            .list_sessions()
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids2, vec![nonempty.id]);
    }
}
