//! Session branching / management helpers layered on [`crate::SessionStore`].
//!
//! Everything here is additive to the core store API (`store.rs`): cloning,
//! renaming, the fork tree, and Markdown/JSON export + JSON import. All
//! multi-row mutations run inside a single transaction so a failure never
//! leaves a half-written session behind.
//!
//! Entry ids are database-wide (`session_entries.id` is a global rowid), so
//! every copy/import allocates fresh ids and remaps parent links through an
//! `old id -> new id` map.

use crate::error::{map_sqlite, unknown_entry, unknown_session};
use crate::timestamp::{format_ts, now_iso, parse_ts};
use crate::{Result, SessionStore};
use chrono::{DateTime, Utc};
use porcupine_core::{ContentBlock, PorcupineError, SessionEntry, SessionEntryKind, SessionInfo};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Version tag written into [`SessionExport`] documents.
pub const EXPORT_FORMAT_VERSION: u32 = 1;

/// One node of a session fork tree (see [`SessionStore::session_tree`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeNode {
    pub id: String,
    pub title: Option<String>,
    pub parent_session_id: Option<String>,
    pub branch_point_entry_id: Option<i64>,
    /// 0 for the root of the returned tree, 1 for its direct children, ...
    pub depth: usize,
    pub entry_count: usize,
    pub updated_at: DateTime<Utc>,
    /// First user message of the session (or the branch-point excerpt).
    pub preview: String,
}

/// Exported entry of a session (the document form of [`SessionEntryKind`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionExportEntry {
    /// Position in the depth-first traversal of the exported session's tree.
    pub id: i64,
    /// Id (in the same numbering) of the parent entry, `None` for a root.
    #[serde(default)]
    pub parent_id: Option<i64>,
    #[serde(flatten)]
    pub kind: SessionEntryKind,
    #[serde(default)]
    pub created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub token_estimate: Option<u64>,
}

/// Self-contained JSON document describing one session.
///
/// Produced by [`SessionStore::export_session_json`] and consumed by
/// [`SessionStore::import_session_json`]. `version` is
/// [`EXPORT_FORMAT_VERSION`]; imports of a newer version are rejected.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionExport {
    pub version: u32,
    #[serde(default)]
    pub exported_at: Option<DateTime<Utc>>,
    /// Source session info. The `id`, `created_at`, `updated_at`, `head_entry_id`
    /// and `branch_point_entry_id` fields are advisory only: an import always
    /// allocates a fresh session with fresh timestamps.
    pub session: SessionInfo,
    #[serde(default)]
    pub entries: Vec<SessionExportEntry>,
    /// Structural summary of the exported entries (total count, messages,
    /// assistant messages). Lets importers/readers sanity check a document.
    #[serde(default)]
    pub stats: SessionExportStats,
}

/// Structural summary carried inside a [`SessionExport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionExportStats {
    pub entry_count: usize,
    pub message_count: usize,
    pub assistant_count: usize,
}

impl SessionStore {
    // ----------------------------------------------------------------------
    // Clone / rename
    // ----------------------------------------------------------------------

    /// Deep-copy the WHOLE session (every entry of every branch, including
    /// plan, compaction and custom entries) into a brand-new session.
    ///
    /// The new session gets a fresh UUID, its title becomes `"<orig> (clone)"`
    /// (or `"clone"` when the source has no title), and every entry id/parent
    /// link is remapped to fresh rows while the source timestamps are kept.
    /// The head entry is copied too, so the clone's head path is identical to
    /// the source's. The copy runs in one transaction; the source session is
    /// never modified.
    pub fn clone_session(&self, session_id: &str) -> Result<SessionInfo> {
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;
        let source = require_session_conn(&tx, session_id)?;
        let all = load_entries_conn(&tx, session_id)?;

        let new_id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let new_title = clone_title(source.title.as_deref());
        tx.execute(
            "INSERT INTO sessions (id, title, cwd, model, created_at, updated_at, \
             head_entry_id, parent_session_id, branch_point_entry_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, NULL, NULL)",
            params![new_id, new_title, source.cwd, source.model, now],
        )
        .map_err(map_sqlite)?;

        let mut remap: HashMap<i64, i64> = HashMap::with_capacity(all.len());
        let mut last_new_id: Option<i64> = None;
        for entry in &all {
            // Rows are ordered by id so a parent (created earlier) is always
            // mapped before its children.
            let mapped_parent = match entry.parent_id {
                Some(p) => Some(*remap.get(&p).ok_or_else(|| {
                    PorcupineError::Storage(format!(
                        "clone of {session_id}: parent {p} missing from copied entries"
                    ))
                })?),
                None => None,
            };
            let new_row_id = insert_entry_row(
                &tx,
                &new_id,
                mapped_parent,
                &entry.kind,
                entry.token_estimate,
                &format_ts(entry.created_at),
            )?;
            remap.insert(entry.id, new_row_id);
            last_new_id = Some(new_row_id);
        }
        // The clone's head mirrors the source head (which may point at an
        // abandoned branch, not at the last row).
        let new_head = match source.head_entry_id {
            Some(old_head) => Some(*remap.get(&old_head).ok_or_else(|| {
                PorcupineError::Storage(format!(
                    "clone of {session_id}: head entry {old_head} missing from copied entries"
                ))
            })?),
            None => last_new_id,
        };
        set_head_tx(&tx, &new_id, new_head, &now)?;
        tx.commit().map_err(map_sqlite)?;
        drop(conn);
        self.require_session(&new_id)
    }

    /// Rename a session. The title is trimmed and must not be empty.
    pub fn rename_session(&self, session_id: &str, title: &str) -> Result<()> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(PorcupineError::Session(
                "session title must not be empty".to_string(),
            ));
        }
        self.update_session_title(session_id, trimmed)
    }

    // ----------------------------------------------------------------------
    // Fork tree
    // ----------------------------------------------------------------------

    /// The fork tree rooted at the top-most ancestor of `session_id`,
    /// flattened in pre-order (depth 0 = root).
    ///
    /// If `session_id` is a descendant, its ancestors are walked first so the
    /// returned list is always the full tree containing it. Siblings are
    /// ordered by `updated_at` ascending (ties broken by `created_at`, then
    /// id for determinism). `preview` is a snippet of the first user message
    /// of the session, falling back to a one-line excerpt of the branch point.
    pub fn session_tree(&self, session_id: &str) -> Result<Vec<SessionTreeNode>> {
        let conn = self.lock();
        let sessions = load_sessions_conn(&conn)?;
        let root_id = resolve_root(&sessions, session_id)?;

        let mut children: HashMap<String, Vec<SessionInfo>> = HashMap::new();
        let mut by_id: HashMap<String, SessionInfo> = HashMap::new();
        for info in sessions {
            if let Some(parent) = &info.parent_session_id {
                children
                    .entry(parent.clone())
                    .or_default()
                    .push(info.clone());
            }
            by_id.insert(info.id.clone(), info);
        }
        for kids in children.values_mut() {
            kids.sort_by(|a, b| {
                (a.updated_at, a.created_at, &a.id).cmp(&(b.updated_at, b.created_at, &b.id))
            });
        }

        let mut out: Vec<SessionTreeNode> = Vec::new();
        let mut stack: Vec<(String, usize)> = vec![(root_id, 0)];
        let mut seen: Vec<String> = Vec::new();
        while let Some((id, depth)) = stack.pop() {
            if seen.iter().any(|s| s == &id) {
                // Defensive: a corrupt parent cycle must not loop forever.
                continue;
            }
            seen.push(id.clone());
            let Some(info) = by_id.get(&id) else {
                continue;
            };
            let entry_count = count_entries_conn(&conn, &id)? as usize;
            let preview = preview_conn(&conn, info)?;
            out.push(SessionTreeNode {
                id: info.id.clone(),
                title: info.title.clone(),
                parent_session_id: info.parent_session_id.clone(),
                branch_point_entry_id: info.branch_point_entry_id,
                depth,
                entry_count,
                updated_at: info.updated_at,
                preview,
            });
            if let Some(kids) = children.get(&id) {
                // Push in reverse so the ascending order pops first.
                for kid in kids.iter().rev() {
                    stack.push((kid.id.clone(), depth + 1));
                }
            }
        }
        Ok(out)
    }

    /// Ids of the ancestors of `session_id`, nearest parent first, excluding
    /// `session_id` itself. Used by the tree walk and available to CLI/TUI.
    pub fn session_ancestors(&self, session_id: &str) -> Result<Vec<String>> {
        let conn = self.lock();
        let sessions = load_sessions_conn(&conn)?;
        let by_id: HashMap<&str, &SessionInfo> =
            sessions.iter().map(|s| (s.id.as_str(), s)).collect();
        if !by_id.contains_key(session_id) {
            return Err(unknown_session(session_id));
        }
        let mut out = Vec::new();
        let mut seen: Vec<&str> = vec![session_id];
        let mut current = by_id[session_id].parent_session_id.as_deref();
        while let Some(parent) = current {
            if seen.contains(&parent) {
                break;
            }
            seen.push(parent);
            out.push(parent.to_string());
            current = by_id
                .get(parent)
                .and_then(|s| s.parent_session_id.as_deref());
        }
        Ok(out)
    }

    // ----------------------------------------------------------------------
    // Export / import
    // ----------------------------------------------------------------------

    /// Snapshot a session as a [`SessionExport`] document (session info plus
    /// every entry in depth-first tree order with positional ids).
    pub fn session_export(&self, session_id: &str) -> Result<SessionExport> {
        let conn = self.lock();
        let info = require_session_conn(&conn, session_id)?;
        let entries = load_entries_conn(&conn, session_id)?;
        let rows = flatten_entries(&entries, info.head_entry_id);

        let mut stats = SessionExportStats {
            entry_count: rows.len(),
            ..SessionExportStats::default()
        };
        for e in &rows {
            if let SessionEntryKind::Message { message } = &e.kind {
                stats.message_count += 1;
                if message.role == porcupine_core::Role::Assistant {
                    stats.assistant_count += 1;
                }
            }
        }
        Ok(SessionExport {
            version: EXPORT_FORMAT_VERSION,
            exported_at: Some(Utc::now()),
            session: info,
            entries: rows,
            stats,
        })
    }

    /// Export a session as pretty-printed JSON ([`SessionExport`]).
    pub fn export_session_json(&self, session_id: &str) -> Result<String> {
        let doc = self.session_export(session_id)?;
        Ok(serde_json::to_string_pretty(&doc)?)
    }

    /// Export a session straight to a JSON file (pretty-printed).
    pub fn export_session_json_to_path(
        &self,
        session_id: &str,
        path: &std::path::Path,
    ) -> Result<()> {
        let json = self.export_session_json(session_id)?;
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| PorcupineError::Io(format!("create dir {}: {e}", parent.display())))?;
        }
        std::fs::write(path, json)
            .map_err(|e| PorcupineError::Io(format!("write {}: {e}", path.display())))
    }

    /// Render a session as Markdown: a YAML-ish front-matter header (title,
    /// id, cwd, model, timestamps) followed by one section per message
    /// (role, text, thinking and tool calls summarised).
    pub fn export_session_markdown(&self, session_id: &str) -> Result<String> {
        let conn = self.lock();
        let info = require_session_conn(&conn, session_id)?;
        let entries = path_to_head(&conn, session_id, info.head_entry_id)?;

        let mut out = String::new();
        out.push_str("---\n");
        out.push_str(&format!("title: {}\n", yaml_scalar(info.title.as_deref())));
        out.push_str(&format!("id: {}\n", yaml_scalar(Some(&info.id))));
        if let Some(model) = &info.model {
            out.push_str(&format!("model: {}\n", yaml_scalar(Some(model))));
        }
        out.push_str(&format!("cwd: {}\n", yaml_scalar(Some(&info.cwd))));
        if let Some(parent) = &info.parent_session_id {
            out.push_str(&format!(
                "parent_session_id: {}\n",
                yaml_scalar(Some(parent))
            ));
        }
        if let Some(bp) = info.branch_point_entry_id {
            out.push_str(&format!("branch_point_entry_id: {bp}\n"));
        }
        out.push_str(&format!("created_at: {}\n", format_ts(info.created_at)));
        out.push_str(&format!("updated_at: {}\n", format_ts(info.updated_at)));
        out.push_str(&format!("entries: {}\n", entries.len()));
        out.push_str("---\n\n");
        out.push_str(&format!(
            "# {}\n\n",
            info.title.as_deref().unwrap_or("(untitled session)")
        ));

        for (idx, entry) in entries.iter().enumerate() {
            let n = idx + 1;
            match &entry.kind {
                SessionEntryKind::Message { message } => {
                    out.push_str(&format!(
                        "## {n}. {} · {}\n\n",
                        message.role.as_str(),
                        format_ts(entry.created_at)
                    ));
                    for block in &message.content {
                        match block {
                            ContentBlock::Text { text } => {
                                out.push_str(text.trim_end());
                                out.push_str("\n\n");
                            }
                            ContentBlock::Thinking { thinking, .. } => {
                                out.push_str("> _thinking_: ");
                                out.push_str(&one_line(thinking, 400));
                                out.push_str("\n\n");
                            }
                            ContentBlock::ToolCall {
                                name, arguments, ..
                            } => {
                                out.push_str(&format!(
                                    "- tool_call `{name}` {}\n",
                                    one_line(&arguments.to_string(), 200)
                                ));
                            }
                            ContentBlock::ToolResult {
                                tool_name,
                                content,
                                is_error,
                                ..
                            } => {
                                out.push_str(&format!(
                                    "- tool_result{}{} {}\n",
                                    tool_name
                                        .as_deref()
                                        .map(|n| format!(" `{n}`"))
                                        .unwrap_or_default(),
                                    if *is_error { " (error)" } else { "" },
                                    one_line(content, 200)
                                ));
                            }
                            ContentBlock::Image { mime_type, .. } => {
                                out.push_str(&format!("- image ({mime_type})\n"));
                            }
                        }
                    }
                    out.push('\n');
                }
                SessionEntryKind::Plan { plan } => {
                    out.push_str(&format!(
                        "## {n}. plan · {}\n\n",
                        format_ts(entry.created_at)
                    ));
                    out.push_str(plan.render_text().trim_end());
                    out.push_str("\n\n");
                }
                SessionEntryKind::Compaction { summary, .. } => {
                    out.push_str(&format!(
                        "## {n}. compaction · {}\n\n",
                        format_ts(entry.created_at)
                    ));
                    out.push_str(summary.trim_end());
                    out.push_str("\n\n");
                }
                SessionEntryKind::Custom { name, value } => {
                    out.push_str(&format!("## {n}. custom `{name}`\n\n"));
                    out.push_str(&format!(
                        "```json\n{}\n```\n\n",
                        serde_json::to_string_pretty(value)?
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Import a [`SessionExport`] JSON document as a brand-new session.
    ///
    /// A fresh session id is allocated, the title gets an `" (imported)"`
    /// suffix, and entry ids/parent links are remapped to fresh rows. The
    /// document's own ids are never reused, so an import can never overwrite
    /// or collide with an existing session.
    pub fn import_session_json(&self, json: &str) -> Result<String> {
        let doc: SessionExport = serde_json::from_str(json)
            .map_err(|e| PorcupineError::Json(format!("invalid session export: {e}")))?;
        if doc.version > EXPORT_FORMAT_VERSION {
            return Err(PorcupineError::Json(format!(
                "unsupported session export version {} (max {EXPORT_FORMAT_VERSION})",
                doc.version
            )));
        }
        let mut conn = self.lock();
        let tx = conn.transaction().map_err(map_sqlite)?;

        let new_id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let title = import_title(doc.session.title.as_deref());
        tx.execute(
            "INSERT INTO sessions (id, title, cwd, model, created_at, updated_at, \
             head_entry_id, parent_session_id, branch_point_entry_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, NULL, NULL, NULL)",
            params![new_id, title, doc.session.cwd, doc.session.model, now],
        )
        .map_err(map_sqlite)?;

        let mut remap: HashMap<i64, i64> = HashMap::with_capacity(doc.entries.len());
        let mut last_new_id: Option<i64> = None;
        for entry in &doc.entries {
            let mapped_parent = match entry.parent_id {
                Some(p) => match remap.get(&p) {
                    Some(new_p) => Some(*new_p),
                    // A dangling parent is rejected rather than silently
                    // re-rooted: the document is malformed.
                    None => {
                        return Err(PorcupineError::Json(format!(
                            "import: entry {} references missing parent {p}",
                            entry.id
                        )))
                    }
                },
                None => None,
            };
            let created = entry
                .created_at
                .map(format_ts)
                .unwrap_or_else(|| now.clone());
            let mut kind = entry.kind.clone();
            remap_id_fields(&mut kind, &remap);
            let new_row_id = insert_entry_row(
                &tx,
                &new_id,
                mapped_parent,
                &kind,
                entry.token_estimate,
                &created,
            )?;
            remap.insert(entry.id, new_row_id);
            last_new_id = Some(new_row_id);
        }
        // The document's `head_entry_id` is positional (see `flatten_entries`).
        let new_head = match doc.session.head_entry_id {
            Some(old_head) => {
                Some(*remap.get(&old_head).unwrap_or(&last_new_id.ok_or_else(|| {
                    PorcupineError::Json(format!(
                        "import: head entry {old_head} missing from the exported entries"
                    ))
                })?))
            }
            None => last_new_id,
        };
        set_head_tx(&tx, &new_id, new_head, &now)?;
        tx.commit().map_err(map_sqlite)?;
        Ok(new_id)
    }

    /// Read a [`SessionExport`] JSON file and import it
    /// (see [`SessionStore::import_session_json`]). Returns the new session id.
    pub fn import_session_json_from_path(&self, path: &std::path::Path) -> Result<String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| PorcupineError::Io(format!("read {}: {e}", path.display())))?;
        self.import_session_json(&text)
    }
}

// --------------------------------------------------------------------------
// Helpers
// --------------------------------------------------------------------------

const SESSION_COLUMNS: &str = "id, title, cwd, model, created_at, updated_at, \
     head_entry_id, parent_session_id, branch_point_entry_id";

const ENTRY_COLUMNS: &str = "id, session_id, parent_id, kind, payload, token_estimate, created_at";

fn session_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionInfo> {
    let created_raw: String = row.get(4)?;
    let updated_raw: String = row.get(5)?;
    let created_at = parse_ts(&created_raw).map_err(to_sql_err)?;
    let updated_at = parse_ts(&updated_raw).map_err(to_sql_err)?;
    Ok(SessionInfo {
        id: row.get(0)?,
        title: row.get(1)?,
        cwd: row.get(2)?,
        model: row.get(3)?,
        created_at,
        updated_at,
        head_entry_id: row.get(6)?,
        parent_session_id: row.get(7)?,
        branch_point_entry_id: row.get(8)?,
    })
}

fn entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionEntry> {
    let payload: String = row.get(4)?;
    let created_raw: String = row.get(6)?;
    let kind: SessionEntryKind = serde_json::from_str(&payload).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(
            4,
            rusqlite::types::Type::Text,
            Box::new(std::io::Error::other(e.to_string())),
        )
    })?;
    let created_at = parse_ts(&created_raw).map_err(to_sql_err)?;
    Ok(SessionEntry {
        id: row.get(0)?,
        session_id: row.get(1)?,
        parent_id: row.get(2)?,
        kind,
        created_at,
        token_estimate: row.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
    })
}

fn to_sql_err(err: PorcupineError) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        0,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::other(err.to_string())),
    )
}

fn require_session_conn(conn: &Connection, session_id: &str) -> Result<SessionInfo> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions WHERE id = ?1");
    conn.query_row(&sql, params![session_id], session_from_row)
        .optional()
        .map_err(map_sqlite)?
        .ok_or_else(|| unknown_session(session_id))
}

fn load_sessions_conn(conn: &Connection) -> Result<Vec<SessionInfo>> {
    let sql = format!("SELECT {SESSION_COLUMNS} FROM sessions ORDER BY id ASC");
    let mut stmt = conn.prepare(&sql).map_err(map_sqlite)?;
    let rows = stmt
        .query_map([], session_from_row)
        .map_err(map_sqlite)?
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(map_sqlite)?;
    Ok(rows)
}

fn load_entries_conn(conn: &Connection, session_id: &str) -> Result<Vec<SessionEntry>> {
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

fn count_entries_conn(conn: &Connection, session_id: &str) -> Result<u64> {
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM session_entries WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .map_err(map_sqlite)?;
    Ok(count.max(0) as u64)
}

fn set_head_tx(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    head: Option<i64>,
    now: &str,
) -> Result<()> {
    let changed = tx
        .execute(
            "UPDATE sessions SET head_entry_id = ?2, updated_at = ?3 WHERE id = ?1",
            params![session_id, head, now],
        )
        .map_err(map_sqlite)?;
    if changed == 0 {
        return Err(unknown_session(session_id));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_entry_row(
    tx: &rusqlite::Transaction<'_>,
    session_id: &str,
    parent_id: Option<i64>,
    kind: &SessionEntryKind,
    token_estimate: Option<u64>,
    created_at: &str,
) -> Result<i64> {
    let payload = serde_json::to_string(kind)?;
    let tag = match kind {
        SessionEntryKind::Message { .. } => "message",
        SessionEntryKind::Plan { .. } => "plan",
        SessionEntryKind::Compaction { .. } => "compaction",
        SessionEntryKind::Custom { .. } => "custom",
    };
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

/// Walk from `head` up to the root, returning the head path in root-first
/// order (empty when the session has no head).
fn path_to_head(
    conn: &Connection,
    session_id: &str,
    head: Option<i64>,
) -> Result<Vec<SessionEntry>> {
    let Some(head) = head else {
        return Ok(Vec::new());
    };
    let by_id: HashMap<i64, SessionEntry> = load_entries_conn(conn, session_id)?
        .into_iter()
        .map(|e| (e.id, e))
        .collect();
    let mut path = Vec::new();
    let mut seen: Vec<i64> = Vec::new();
    let mut current = Some(head);
    while let Some(id) = current {
        if seen.contains(&id) {
            return Err(PorcupineError::Storage(format!(
                "cycle detected in session {session_id} at entry {id}"
            )));
        }
        seen.push(id);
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

/// Rewrite id-valued payload fields (`Compaction::through_entry_id`) through
/// the `old -> new` entry id map, so an exported/imported document keeps its
/// internal pointers valid.
fn remap_id_fields(kind: &mut SessionEntryKind, remap: &HashMap<i64, i64>) {
    if let SessionEntryKind::Compaction {
        through_entry_id, ..
    } = kind
    {
        if let Some(old) = through_entry_id.as_mut() {
            if let Some(new) = remap.get(old) {
                *old = *new;
            }
        }
    }
}

/// Flatten a session's entries into depth-first tree order with positional
/// ids (`1..=n`). The head path comes first (in root-first order) so
/// `head_entry_id` maps directly onto the position of that entry, and every
/// other branch follows in id order.
fn flatten_entries(entries: &[SessionEntry], head: Option<i64>) -> Vec<SessionExportEntry> {
    let head_chain: Vec<i64> = {
        let by_id: HashMap<i64, &SessionEntry> = entries.iter().map(|e| (e.id, e)).collect();
        let mut chain = Vec::new();
        let mut seen: Vec<i64> = Vec::new();
        let mut current = head;
        while let Some(id) = current {
            if seen.contains(&id) {
                break;
            }
            seen.push(id);
            match by_id.get(&id) {
                Some(entry) => {
                    current = entry.parent_id;
                    chain.push(entry.id);
                }
                None => break,
            }
        }
        chain.reverse();
        chain
    };

    let mut order: Vec<&SessionEntry> = Vec::with_capacity(entries.len());
    let by_id: HashMap<i64, &SessionEntry> = entries.iter().map(|e| (e.id, e)).collect();
    for id in &head_chain {
        if let Some(e) = by_id.get(id) {
            order.push(e);
        }
    }
    for e in entries {
        if !head_chain.contains(&e.id) {
            order.push(e);
        }
    }

    let mut position: HashMap<i64, i64> = HashMap::with_capacity(order.len());
    for (idx, entry) in order.iter().enumerate() {
        position.insert(entry.id, idx as i64 + 1);
    }
    order
        .iter()
        .enumerate()
        .map(|(idx, entry)| SessionExportEntry {
            id: idx as i64 + 1,
            parent_id: entry.parent_id.and_then(|p| position.get(&p).copied()),
            kind: entry.kind.clone(),
            created_at: Some(entry.created_at),
            token_estimate: entry.token_estimate,
        })
        .collect()
}

/// Walk parent links up to the top-most ancestor of `session_id`.
fn resolve_root(sessions: &[SessionInfo], session_id: &str) -> Result<String> {
    let by_id: HashMap<&str, &SessionInfo> = sessions.iter().map(|s| (s.id.as_str(), s)).collect();
    if !by_id.contains_key(session_id) {
        return Err(unknown_session(session_id));
    }
    let mut seen: Vec<&str> = vec![session_id];
    let mut current = session_id;
    while let Some(parent) = by_id[current].parent_session_id.as_deref() {
        if seen.contains(&parent) {
            break;
        }
        match by_id.get(parent) {
            // A dangling parent id ends the walk at the last existing session.
            Some(_) => {
                seen.push(parent);
                current = parent;
            }
            None => break,
        }
    }
    Ok(current.to_string())
}

/// `"<orig> (clone)"`, or `"clone"` for an untitled session.
fn clone_title(title: Option<&str>) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("{t} (clone)"),
        None => "clone".to_string(),
    }
}

/// `"<orig> (imported)"`, or `"imported"` for an untitled session.
fn import_title(title: Option<&str>) -> String {
    match title.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) => format!("{t} (imported)"),
        None => "imported".to_string(),
    }
}

/// Preview text for a tree node: the first user message of the session, else
/// a one-line rendering of the entry the session branched from.
fn preview_conn(conn: &Connection, info: &SessionInfo) -> Result<String> {
    const PREVIEW_CHARS: usize = 120;
    let entries = load_entries_conn(conn, &info.id)?;
    for entry in &entries {
        if let SessionEntryKind::Message { message } = &entry.kind {
            if message.role == porcupine_core::Role::User {
                let text = message.text();
                if !text.trim().is_empty() {
                    return Ok(one_line(&text, PREVIEW_CHARS));
                }
            }
        }
    }
    if let (Some(parent), Some(branch_point)) =
        (&info.parent_session_id, info.branch_point_entry_id)
    {
        if let Some(entry) = load_entries_conn(conn, parent)?
            .into_iter()
            .find(|e| e.id == branch_point)
        {
            let excerpt = match &entry.kind {
                SessionEntryKind::Message { message } => message.text(),
                SessionEntryKind::Plan { plan } => plan.render_text(),
                SessionEntryKind::Compaction { summary, .. } => summary.clone(),
                SessionEntryKind::Custom { name, .. } => format!("custom: {name}"),
            };
            return Ok(format!(
                "↳ {}",
                one_line(&excerpt, PREVIEW_CHARS.saturating_sub(2))
            ));
        }
    }
    Ok(String::new())
}

/// Collapse whitespace/newlines and truncate to `max` characters (with `…`).
fn one_line(text: &str, max: usize) -> String {
    let collapsed: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Quote a value as a YAML-ish double-quoted string when it needs quoting.
fn yaml_scalar(value: Option<&str>) -> String {
    match value {
        None => "~".to_string(),
        Some(v) => serde_json::Value::String(v.to_string()).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use porcupine_core::{Message, PlanRecord, Role};

    fn store() -> SessionStore {
        SessionStore::open_in_memory().expect("open in-memory store")
    }

    fn user(text: &str) -> Message {
        Message::new(Role::User, vec![ContentBlock::text(text)])
    }

    fn assistant(text: &str) -> Message {
        Message::new(Role::Assistant, vec![ContentBlock::text(text)])
    }

    // ---- clone -------------------------------------------------------------

    #[test]
    fn clone_session_copies_everything_with_a_new_id_and_leaves_source_untouched() {
        let s = store();
        let src = s
            .create_session_with_id("src", Some("work"), "/proj", Some("model-x"))
            .unwrap();
        s.append_message(&src.id, &user("u1")).unwrap();
        s.append_message(&src.id, &assistant("a1")).unwrap();
        let plan = PlanRecord::new("goal", "obj", &["step one".to_string()]);
        s.append_plan(&src.id, &plan).unwrap();
        s.append_custom(&src.id, "note", &serde_json::json!({"a": 1}))
            .unwrap();
        // A divergent branch that is not on the head path but must be cloned.
        let root = s.entries_all(&src.id).unwrap()[0].id;
        s.append_message_at(&src.id, Some(root), &user("side branch"))
            .unwrap();

        let source_before = s.require_session(&src.id).unwrap();
        let entries_before = s.entries_all(&src.id).unwrap();
        let head_before = s.head(&src.id).unwrap();

        let clone = s.clone_session(&src.id).unwrap();
        assert_ne!(clone.id, src.id);
        assert_eq!(clone.title.as_deref(), Some("work (clone)"));
        assert_eq!(clone.cwd, "/proj");
        assert_eq!(clone.model.as_deref(), Some("model-x"));
        assert_eq!(clone.parent_session_id, None);
        assert_eq!(clone.branch_point_entry_id, None);

        // Every entry copied (all branches), ids remapped, payloads preserved.
        let cloned_entries = s.entries_all(&clone.id).unwrap();
        assert_eq!(cloned_entries.len(), entries_before.len());
        assert!(cloned_entries.iter().all(|e| e.session_id == clone.id));
        for (old, new) in entries_before.iter().zip(cloned_entries.iter()) {
            assert_eq!(old.kind, new.kind);
            assert_eq!(old.token_estimate, new.token_estimate);
            assert_eq!(old.created_at, new.created_at);
            assert!(new.id != old.id || clone.id != src.id);
        }
        // The parent of entry 2 maps onto the clone's own entry 1.
        assert_eq!(cloned_entries[0].parent_id, None);
        assert_eq!(cloned_entries[1].parent_id, Some(cloned_entries[0].id));
        // Head path is identical in content.
        let src_path: Vec<String> = s
            .messages(&src.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        let clone_path: Vec<String> = s
            .messages(&clone.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(src_path, clone_path);
        // The plan lives on the abandoned head path of the source, so it is
        // visible through the clone's full entry set, not its head path.
        assert_eq!(s.latest_plan(&src.id).unwrap(), None);
        assert_eq!(s.latest_plan(&clone.id).unwrap(), None);
        let cloned_plans: Vec<PlanRecord> = cloned_entries
            .iter()
            .filter_map(|e| e.plan().cloned())
            .collect();
        assert_eq!(cloned_plans, vec![plan]);
        // Head mapped, so entry_count/head path length match.
        assert!(s.head(&clone.id).unwrap().is_some());
        assert_eq!(
            s.entries(&clone.id).unwrap().len(),
            s.entries(&src.id).unwrap().len()
        );

        // Source untouched.
        assert_eq!(s.require_session(&src.id).unwrap(), source_before);
        assert_eq!(s.entries_all(&src.id).unwrap(), entries_before);
        assert_eq!(s.head(&src.id).unwrap(), head_before);
        assert_eq!(s.session_count().unwrap(), 2);
    }

    #[test]
    fn clone_untitled_and_empty_sessions() {
        let s = store();
        let empty = s.create_session_with_id("e", None, "/", None).unwrap();
        let clone = s.clone_session(&empty.id).unwrap();
        assert_eq!(clone.title.as_deref(), Some("clone"));
        assert_eq!(clone.head_entry_id, None);
        assert_eq!(s.entry_count(&clone.id).unwrap(), 0);
        assert_eq!(s.clone_session("ghost").unwrap_err().code(), "session");
    }

    #[test]
    fn clone_preserves_abandoned_head_pointer() {
        let s = store();
        let src = s
            .create_session_with_id("src", Some("t"), "/", None)
            .unwrap();
        let first = s.append_message(&src.id, &user("first")).unwrap();
        s.append_message(&src.id, &user("second")).unwrap();
        // Move the head back to the first entry; the clone must mirror it.
        s.set_head(&src.id, first.id).unwrap();
        let clone = s.clone_session(&src.id).unwrap();
        let clone_first = s.entries_all(&clone.id).unwrap()[0].id;
        assert_eq!(s.head(&clone.id).unwrap(), Some(clone_first));
        let texts: Vec<String> = s
            .messages(&clone.id)
            .unwrap()
            .iter()
            .map(|m| m.text())
            .collect();
        assert_eq!(texts, vec!["first"]);
    }

    // ---- rename ------------------------------------------------------------

    #[test]
    fn rename_session_trims_validates_and_bumps_updated_at() {
        let s = store();
        let info = s.create_session(Some("old"), "/", None).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        s.rename_session(&info.id, "  new name  ").unwrap();
        let after = s.require_session(&info.id).unwrap();
        assert_eq!(after.title.as_deref(), Some("new name"));
        assert!(after.updated_at > info.updated_at);

        for bad in ["", "   ", "\t\n"] {
            let err = s.rename_session(&info.id, bad).unwrap_err();
            assert_eq!(err.code(), "session");
            assert!(err.to_string().contains("must not be empty"));
        }
        // The failed renames did not change the title.
        assert_eq!(
            s.require_session(&info.id).unwrap().title.as_deref(),
            Some("new name")
        );
        assert_eq!(
            s.rename_session("ghost", "x").unwrap_err().code(),
            "session"
        );
    }

    // ---- tree --------------------------------------------------------------

    #[test]
    fn session_tree_walks_up_to_the_root_and_lists_descendants_in_pre_order() {
        let s = store();
        let root = s
            .create_session_with_id("root", Some("Root"), "/r", None)
            .unwrap();
        let root_entry = s.append_message(&root.id, &user("root question")).unwrap();

        std::thread::sleep(std::time::Duration::from_millis(3));
        let child_a = s
            .fork_session(&root.id, Some(root_entry.id), Some("A"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let child_b = s
            .fork_session(&root.id, Some(root_entry.id), Some("B"))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(3));
        let grandchild = s.fork_session(&child_b.id, None, Some("B1")).unwrap();

        // Querying from a descendant still returns the whole tree from the root.
        let tree = s.session_tree(&grandchild.id).unwrap();
        let ids: Vec<&str> = tree.iter().map(|n| n.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                root.id.as_str(),
                child_a.id.as_str(),
                child_b.id.as_str(),
                grandchild.id.as_str()
            ]
        );
        let depths: Vec<usize> = tree.iter().map(|n| n.depth).collect();
        assert_eq!(depths, vec![0, 1, 1, 2]);
        assert_eq!(tree[0].parent_session_id, None);
        assert_eq!(tree[0].title.as_deref(), Some("Root"));
        assert_eq!(tree[0].entry_count, 1);
        assert_eq!(tree[0].preview, "root question");
        assert_eq!(tree[1].parent_session_id.as_deref(), Some(root.id.as_str()));
        assert_eq!(tree[1].branch_point_entry_id, Some(root_entry.id));
        assert_eq!(
            tree[3].parent_session_id.as_deref(),
            Some(child_b.id.as_str())
        );
        assert_eq!(tree[3].depth, 2);
        // Children sorted by updated_at ascending.
        assert!(tree[1].updated_at <= tree[2].updated_at);

        // Querying from the root gives the same tree.
        let from_root = s.session_tree(&root.id).unwrap();
        assert_eq!(from_root, tree);

        // Ancestors of the grandchild.
        assert_eq!(
            s.session_ancestors(&grandchild.id).unwrap(),
            vec![child_b.id.clone(), root.id.clone()]
        );
        assert_eq!(s.session_ancestors(&root.id).unwrap(), Vec::<String>::new());
        assert_eq!(s.session_tree("ghost").unwrap_err().code(), "session");
        assert_eq!(s.session_ancestors("ghost").unwrap_err().code(), "session");
    }

    #[test]
    fn session_tree_keeps_sessions_from_other_trees_out() {
        let s = store();
        let a = s
            .create_session_with_id("a", Some("A"), "/a", None)
            .unwrap();
        s.append_message(&a.id, &user("a")).unwrap();
        let b = s
            .create_session_with_id("b", Some("B"), "/b", None)
            .unwrap();
        s.append_message(&b.id, &user("b")).unwrap();
        let tree = s.session_tree(&a.id).unwrap();
        assert_eq!(tree.len(), 1);
        assert_eq!(tree[0].id, a.id);
        assert!(tree.iter().all(|n| n.id != b.id));
    }

    // ---- markdown export ---------------------------------------------------

    #[test]
    fn export_markdown_contains_header_and_messages() {
        let s = store();
        let info = s
            .create_session_with_id("md", Some("Markdown demo"), "/work", Some("gpt-x"))
            .unwrap();
        s.append_message(&info.id, &user("hello world")).unwrap();
        let mut msg = assistant("here is the answer");
        msg.content.push(ContentBlock::thinking("let me think"));
        msg.content.push(ContentBlock::tool_call(
            "call-1",
            "read",
            serde_json::json!({"path": "a.txt"}),
        ));
        s.append_message(&info.id, &msg).unwrap();

        let md = s.export_session_markdown(&info.id).unwrap();
        assert!(md.starts_with("---\n"), "front matter first: {md}");
        assert!(md.contains("title: \"Markdown demo\""));
        assert!(md.contains("id: \"md\""));
        assert!(md.contains("model: \"gpt-x\""));
        assert!(md.contains("cwd: \"/work\""));
        assert!(md.contains("created_at: "));
        assert!(md.contains("updated_at: "));
        assert!(md.contains("# Markdown demo"));
        assert!(md.contains("## 1. user"));
        assert!(md.contains("hello world"));
        assert!(md.contains("## 2. assistant"));
        assert!(md.contains("here is the answer"));
        assert!(md.contains("_thinking_: let me think"));
        assert!(md.contains("tool_call `read`"));

        assert_eq!(
            s.export_session_markdown("ghost").unwrap_err().code(),
            "session"
        );
        // An empty session still renders its header.
        let empty = s.create_session_with_id("empty", None, "/", None).unwrap();
        let md = s.export_session_markdown(&empty.id).unwrap();
        assert!(md.contains("(untitled session)"));
        assert!(md.contains("title: ~"));
    }

    #[test]
    fn export_markdown_summarises_plan_compaction_and_custom_entries() {
        let s = store();
        let info = s
            .create_session_with_id("s", Some("mixed"), "/", None)
            .unwrap();
        s.append_message(&info.id, &user("go")).unwrap();
        s.append_plan(
            &info.id,
            &PlanRecord::new("ship", "objective", &["do it".to_string()]),
        )
        .unwrap();
        s.append_compaction(&info.id, "condensed summary", None, Some(100), Some(10))
            .unwrap();
        s.append_custom(&info.id, "ui.hud", &serde_json::json!({"mode": "cockpit"}))
            .unwrap();
        let md = s.export_session_markdown(&info.id).unwrap();
        assert!(md.contains("plan ·"));
        assert!(md.contains("compaction ·"));
        assert!(md.contains("condensed summary"));
        assert!(md.contains("custom `ui.hud`"));
        assert!(md.contains("\"mode\": \"cockpit\""));
    }

    // ---- json export / import round-trip ------------------------------------

    #[test]
    fn export_import_json_roundtrip_yields_same_messages_roles() {
        let s = store();
        let info = s
            .create_session_with_id("s", Some("round trip"), "/proj", Some("m"))
            .unwrap();
        s.append_message(&info.id, &user("first question")).unwrap();
        s.append_message(&info.id, &assistant("first answer"))
            .unwrap();
        s.append_message(&info.id, &user("second question"))
            .unwrap();
        s.append_plan(&info.id, &PlanRecord::new("g", "o", &["step".to_string()]))
            .unwrap();

        let json = s.export_session_json(&info.id).unwrap();
        let doc: SessionExport = serde_json::from_str(&json).unwrap();
        assert_eq!(doc.version, EXPORT_FORMAT_VERSION);
        assert_eq!(doc.session.id, "s");
        assert_eq!(doc.stats.entry_count, 4);
        assert_eq!(doc.stats.message_count, 3);
        assert_eq!(doc.stats.assistant_count, 1);
        assert!(json.contains("\"version\""));

        let new_id = s.import_session_json(&json).unwrap();
        assert_ne!(new_id, info.id);
        let imported = s.require_session(&new_id).unwrap();
        assert_eq!(imported.title.as_deref(), Some("round trip (imported)"));
        assert_eq!(imported.cwd, "/proj");
        assert_eq!(imported.model.as_deref(), Some("m"));
        assert_eq!(imported.parent_session_id, None);

        let src_msgs = s.messages(&info.id).unwrap();
        let dst_msgs = s.messages(&new_id).unwrap();
        assert_eq!(src_msgs.len(), dst_msgs.len());
        assert_eq!(
            src_msgs.iter().map(|m| m.role).collect::<Vec<_>>(),
            dst_msgs.iter().map(|m| m.role).collect::<Vec<_>>()
        );
        assert_eq!(
            src_msgs.iter().map(|m| m.text()).collect::<Vec<_>>(),
            dst_msgs.iter().map(|m| m.text()).collect::<Vec<_>>()
        );
        assert_eq!(
            s.latest_plan(&new_id).unwrap(),
            s.latest_plan(&info.id).unwrap()
        );
        assert_eq!(
            s.entries(&new_id).unwrap().len(),
            s.entries(&info.id).unwrap().len()
        );
        // Source untouched.
        assert_eq!(s.messages(&info.id).unwrap(), src_msgs);
        assert_eq!(s.session_count().unwrap(), 2);
    }

    #[test]
    fn import_rejects_malformed_documents_without_writing() {
        let s = store();
        assert_eq!(
            s.import_session_json("not json").unwrap_err().code(),
            "json"
        );
        assert_eq!(s.import_session_json("{}").unwrap_err().code(), "json");

        let mut doc = SessionExport {
            version: EXPORT_FORMAT_VERSION + 1,
            exported_at: None,
            session: SessionInfo {
                id: "x".into(),
                title: Some("future".into()),
                cwd: "/".into(),
                model: None,
                created_at: Utc::now(),
                updated_at: Utc::now(),
                head_entry_id: None,
                parent_session_id: None,
                branch_point_entry_id: None,
            },
            entries: Vec::new(),
            stats: SessionExportStats::default(),
        };
        let err = s
            .import_session_json(&serde_json::to_string(&doc).unwrap())
            .unwrap_err();
        assert_eq!(err.code(), "json");
        assert!(err
            .to_string()
            .contains("unsupported session export version"));

        // A dangling parent reference is rejected.
        doc.version = EXPORT_FORMAT_VERSION;
        doc.entries.push(SessionExportEntry {
            id: 1,
            parent_id: Some(99),
            kind: SessionEntryKind::Message {
                message: user("orphan"),
            },
            created_at: None,
            token_estimate: None,
        });
        let err = s
            .import_session_json(&serde_json::to_string(&doc).unwrap())
            .unwrap_err();
        assert_eq!(err.code(), "json");
        assert!(err.to_string().contains("missing parent"));

        // Nothing was written by any failed import.
        assert_eq!(s.session_count().unwrap(), 0);
    }

    #[test]
    fn import_remaps_structural_parent_links() {
        let s = store();
        let info = s
            .create_session_with_id("s", Some("struct"), "/", None)
            .unwrap();
        let e1 = s.append_message(&info.id, &user("m1")).unwrap();
        let e2 = s
            .append_compaction(&info.id, "sum", Some(e1.id), Some(50), Some(5))
            .unwrap();
        assert_eq!(e2.parent_id, Some(e1.id));

        let json = s.export_session_json(&info.id).unwrap();
        let new_id = s.import_session_json(&json).unwrap();
        let entries = s.entries(&new_id).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].parent_id, Some(entries[0].id));
        match &entries[1].kind {
            SessionEntryKind::Compaction {
                through_entry_id,
                summary,
                tokens_before,
                tokens_after,
            } => {
                // id-valued payload fields are remapped to the imported rows.
                assert_eq!(summary, "sum");
                assert_eq!(*through_entry_id, Some(entries[0].id));
                assert_eq!(*tokens_before, Some(50));
                assert_eq!(*tokens_after, Some(5));
            }
            other => panic!("expected compaction, got {other:?}"),
        }
    }

    #[test]
    fn export_and_import_through_files() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("sessions.db");
        let path = dir.path().join("out").join("export.json");
        let s = SessionStore::open(&db).unwrap();
        let info = s
            .create_session_with_id("f", Some("file io"), "/w", None)
            .unwrap();
        s.append_message(&info.id, &user("persist me")).unwrap();

        s.export_session_json_to_path(&info.id, &path).unwrap();
        assert!(path.exists());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("persist me"));

        let new_id = s.import_session_json_from_path(&path).unwrap();
        assert_ne!(new_id, "f");
        let msgs = s.messages(&new_id).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].text(), "persist me");

        let missing = s
            .import_session_json_from_path(&dir.path().join("nope.json"))
            .unwrap_err();
        assert_eq!(missing.code(), "io");
    }
}
