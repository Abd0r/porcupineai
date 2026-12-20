//! `session_search`: keyword search across every stored session.
//!
//! ## Where the sessions live
//!
//! Sessions are persisted as an append-only JSONL archive at
//! `<home_dir>/sessions.jsonl` (one JSON record per line) — see
//! [`default_session_file`], [`append_session`] and [`append_message`]. This
//! module is the reader/writer for that archive: `porcupine-tools` must not
//! depend on `porcupine-storage` (the dependency graph runs
//! storage -> agent -> tools), so the archive is the surface the tool searches
//! and the CLI/TUI/agent append to. `ToolContext::home_dir` is
//! `$PORCUPINE_RS_HOME` (or `~/.porcupine-rs`), so the default constructor
//! honours `PORCUPINE_RS_HOME` automatically.
//!
//! Records:
//! - `{"type":"session","session":{...SessionInfo...}}`
//! - `{"type":"message","session_id":"...","message":{...Message...}}`
//! - anything else is ignored (forward compatible).
//!
//! ## Matching rules
//!
//! The query is split on whitespace into lower-cased terms (duplicates
//! removed). A *hit* is a session title or one message in which **every**
//! term appears as a case-insensitive substring. Hits are ranked by the total
//! number of term occurrences, then newest first, then session id + role for
//! a deterministic order. Each rendered hit shows the session id prefix
//! (first 8 chars), the role (`title`, `user`, `assistant`, ...), the session
//! title, the timestamp, the score and a snippet around the first match.

use crate::util::{opt_str, opt_u64, req_str};
use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, SessionInfo, ToolContext, ToolDefinition, ToolOutput, ToolRisk,
    ToolTrait,
};
use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

/// Default maximum number of hits returned when `limit` is omitted.
pub const DEFAULT_SEARCH_LIMIT: usize = 10;
/// Hard cap so a huge `limit` cannot flood the model context.
pub const MAX_SEARCH_LIMIT: usize = 100;
/// Characters of context kept on each side of a match in a snippet.
const SNIPPET_RADIUS: usize = 70;
/// Characters shown from the start of a message that matched without a
/// single obvious match position (e.g. multi-term spread matches).
const SNIPPET_HEAD: usize = 160;

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHit {
    pub session_id: String,
    pub title: Option<String>,
    /// `"title"` for a title hit, otherwise the message role
    /// (`user` / `assistant` / `system` / `tool`).
    pub role: String,
    /// ISO-8601 timestamp of the message (or of the session for title hits).
    pub timestamp: Option<String>,
    /// Snippet of the matching text with the match position kept in view.
    pub snippet: String,
    /// Number of occurrences of the query terms in the matched text.
    pub score: usize,
}

/// `session_search` tool: searches `<home_dir>/sessions.jsonl`.
pub struct SessionSearchTool {
    archive: Option<PathBuf>,
}

impl SessionSearchTool {
    /// Tool that resolves `<ctx.home_dir>/sessions.jsonl` on each call.
    pub fn new() -> Self {
        Self { archive: None }
    }

    /// Tool bound to an explicit archive file (tests, or a non-default home).
    pub fn with_archive_path(path: impl Into<PathBuf>) -> Self {
        Self {
            archive: Some(path.into()),
        }
    }

    fn resolve_path(&self, ctx: &ToolContext) -> PathBuf {
        match &self.archive {
            Some(path) => path.clone(),
            None => default_session_file(&ctx.home_dir),
        }
    }
}

impl Default for SessionSearchTool {
    fn default() -> Self {
        Self::new()
    }
}

/// Lower-case whitespace-separated query terms (duplicates removed, order kept).
fn query_terms(query: &str) -> Vec<String> {
    let mut terms: Vec<String> = Vec::new();
    for raw in query.split_whitespace() {
        let term = raw.to_lowercase();
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    terms
}

fn count_occurrences(haystack_lower: &str, term: &str) -> usize {
    if term.is_empty() {
        return 0;
    }
    haystack_lower.matches(term).count()
}

/// Extract a snippet around the first term occurrence, on char boundaries.
fn snippet_around(text: &str, terms: &[String]) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.is_empty() {
        return String::new();
    }
    let lower = flat.to_lowercase();
    let Some(byte_idx) = terms.iter().filter_map(|t| lower.find(t.as_str())).min() else {
        return truncate_chars(&flat, SNIPPET_HEAD);
    };
    let match_char = lower[..byte_idx].chars().count();
    let total_chars = flat.chars().count();
    let start_char = match_char.saturating_sub(SNIPPET_RADIUS);
    let end_char = (match_char + SNIPPET_RADIUS).min(total_chars);
    let mut out = String::new();
    if start_char > 0 {
        out.push('…');
    }
    out.extend(flat.chars().skip(start_char).take(end_char - start_char));
    if end_char < total_chars {
        out.push('…');
    }
    out
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A stored session flattened into its messages, as read from the session
/// JSONL file (`<home>/sessions.jsonl`).
struct StoredSession {
    info: SessionInfo,
    /// `(role, created_at, searchable text)` for every message of the session.
    messages: Vec<(String, String, String)>,
}

/// Read every session record from the JSONL file.
///
/// The file is append-only: one JSON object per line, each one of
/// - a session record `{"type":"session", "session": {...SessionInfo...}}`,
/// - a message record `{"type":"message", "session_id": "...", "message": {...Message...}}`,
/// - or any other typed record (ignored here).
///
/// Blank and malformed lines are skipped rather than failing the search, so a
/// truncated tail from a crash cannot break the tool.
fn load_sessions(path: &Path) -> Result<Vec<StoredSession>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(PorcupineError::Io(format!(
                "open session file {}: {e}",
                path.display()
            )))
        }
    };
    let mut order: Vec<String> = Vec::new();
    let mut by_id: std::collections::HashMap<String, StoredSession> =
        std::collections::HashMap::new();
    for line in BufReader::new(file).lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        match value.get("type").and_then(|t| t.as_str()) {
            Some("session") => {
                let Some(session) = value.get("session") else {
                    continue;
                };
                let Ok(info) = serde_json::from_value::<SessionInfo>(session.clone()) else {
                    continue;
                };
                if !by_id.contains_key(&info.id) {
                    order.push(info.id.clone());
                }
                let entry = by_id.entry(info.id.clone()).or_insert(StoredSession {
                    info: info.clone(),
                    messages: Vec::new(),
                });
                entry.info = info;
            }
            Some("message") => {
                let Some(session_id) = value.get("session_id").and_then(|s| s.as_str()) else {
                    continue;
                };
                let Some(message) = value.get("message") else {
                    continue;
                };
                let Ok(message) =
                    serde_json::from_value::<porcupine_core::Message>(message.clone())
                else {
                    continue;
                };
                let Some(entry) = by_id.get_mut(session_id) else {
                    continue;
                };
                entry.messages.push((
                    message.role.as_str().to_string(),
                    message
                        .created_at
                        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
                        .unwrap_or_default(),
                    searchable_text(&message),
                ));
            }
            _ => {}
        }
    }
    let sessions = order
        .into_iter()
        .filter_map(|id| by_id.remove(&id))
        .collect();
    Ok(sessions)
}

/// Search the session JSONL file for `query`.
///
/// Returns `(hits, total_matching_hits, sessions_searched)` where `hits` is
/// truncated to `limit`. A missing file is an empty search.
pub fn search_session_file(
    path: &Path,
    query: &str,
    limit: usize,
) -> Result<(Vec<SessionHit>, usize, usize)> {
    let terms = query_terms(query);
    let limit = limit.clamp(1, MAX_SEARCH_LIMIT);
    let sessions = load_sessions(path)?;
    let session_total = sessions.len();
    if terms.is_empty() {
        return Ok((Vec::new(), 0, session_total));
    }
    let mut hits: Vec<SessionHit> = Vec::new();

    for session in &sessions {
        let info = &session.info;
        let title_lower = info.title.clone().unwrap_or_default().to_lowercase();
        if !title_lower.is_empty() && terms.iter().all(|t| title_lower.contains(t.as_str())) {
            let score: usize = terms
                .iter()
                .map(|t| count_occurrences(&title_lower, t))
                .sum();
            hits.push(SessionHit {
                session_id: info.id.clone(),
                title: info.title.clone(),
                role: "title".to_string(),
                timestamp: Some(
                    info.updated_at
                        .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
                ),
                snippet: snippet_around(info.title.as_deref().unwrap_or(""), &terms),
                score,
            });
        }
        for (role, created_at, haystack) in &session.messages {
            if haystack.trim().is_empty() {
                continue;
            }
            let lower = haystack.to_lowercase();
            if !terms.iter().all(|t| lower.contains(t.as_str())) {
                continue;
            }
            let score: usize = terms.iter().map(|t| count_occurrences(&lower, t)).sum();
            hits.push(SessionHit {
                session_id: info.id.clone(),
                title: info.title.clone(),
                role: role.clone(),
                timestamp: (!created_at.is_empty()).then(|| created_at.clone()),
                snippet: snippet_around(haystack, &terms),
                score,
            });
        }
    }

    // Rank: more term occurrences first, then newest first, then session id
    // and role for a deterministic total order.
    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.timestamp.cmp(&a.timestamp))
            .then_with(|| a.session_id.cmp(&b.session_id))
            .then_with(|| a.role.cmp(&b.role))
    });
    let total = hits.len();
    hits.truncate(limit);
    Ok((hits, total, session_total))
}

/// Plain searchable text of a message: text, thinking, tool names/arguments,
/// tool results and image mime types (the image bytes are not searched).
fn searchable_text(message: &porcupine_core::Message) -> String {
    let mut haystack = message.text();
    for block in &message.content {
        match block {
            porcupine_core::ContentBlock::Text { .. } => {}
            porcupine_core::ContentBlock::Thinking { thinking, .. } => {
                haystack.push(' ');
                haystack.push_str(thinking);
            }
            porcupine_core::ContentBlock::ToolCall {
                name, arguments, ..
            } => {
                haystack.push(' ');
                haystack.push_str(name);
                haystack.push(' ');
                haystack.push_str(&arguments.to_string());
            }
            porcupine_core::ContentBlock::ToolResult {
                tool_name, content, ..
            } => {
                if let Some(name) = tool_name {
                    haystack.push(' ');
                    haystack.push_str(name);
                }
                haystack.push(' ');
                haystack.push_str(content);
            }
            porcupine_core::ContentBlock::Image { mime_type, .. } => {
                haystack.push(' ');
                haystack.push_str(mime_type);
            }
        }
    }
    haystack
}

/// The default session archive path for a state directory.
pub fn default_session_file(home_dir: &Path) -> PathBuf {
    home_dir.join("sessions.jsonl")
}

/// Ensure the archive file and its parent directory exist (a search never
/// creates the file; only a writer does).
pub fn ensure_session_file(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| PorcupineError::Io(format!("create dir {}: {e}", parent.display())))?;
    }
    Ok(())
}

/// Append one record line to the file, creating it when needed.
pub fn append_record(path: &Path, record: &serde_json::Value) -> Result<()> {
    ensure_session_file(path)?;
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| PorcupineError::Io(format!("open {}: {e}", path.display())))?;
    writeln!(file, "{}", serde_json::to_string(record)?)
        .map_err(|e| PorcupineError::Io(format!("write {}: {e}", path.display())))?;
    file.flush()
        .map_err(|e| PorcupineError::Io(format!("flush {}: {e}", path.display())))?;
    Ok(())
}

/// Append a session header record to the archive.
pub fn append_session(path: &Path, info: &SessionInfo) -> Result<()> {
    append_record(
        path,
        &serde_json::json!({"type": "session", "session": info}),
    )
}

/// Append a message record for a session to the archive.
pub fn append_message(
    path: &Path,
    session_id: &str,
    message: &porcupine_core::Message,
) -> Result<()> {
    append_record(
        path,
        &serde_json::json!({"type": "message", "session_id": session_id, "message": message}),
    )
}

/// Rewrite the archive so a session's current head path is what searches see.
///
/// The archive is append-only while a turn runs; this compaction rewrites it
/// atomically with, for each session, one header record plus its head-path
/// messages (dropping abandoned branches and superseded headers). Used after
/// a session is rewound/branched so search reflects the live history.
pub fn sync_session_file(path: &Path, sessions: &[StoredSessionSnapshot]) -> Result<()> {
    let mut out = String::new();
    for session in sessions {
        out.push_str(&serde_json::to_string(
            &serde_json::json!({"type": "session", "session": session.info}),
        )?);
        out.push('\n');
        for message in &session.messages {
            out.push_str(&serde_json::to_string(&serde_json::json!({
                "type": "message",
                "session_id": session.info.id,
                "message": message,
            }))?);
            out.push('\n');
        }
    }
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)
            .map_err(|e| PorcupineError::Io(format!("create dir {}: {e}", parent.display())))?;
    }
    let tmp = path.with_extension("jsonl.tmp");
    {
        let mut file = File::create(&tmp)
            .map_err(|e| PorcupineError::Io(format!("create {}: {e}", tmp.display())))?;
        file.write_all(out.as_bytes())
            .map_err(|e| PorcupineError::Io(format!("write {}: {e}", tmp.display())))?;
        file.flush()
            .map_err(|e| PorcupineError::Io(format!("flush {}: {e}", tmp.display())))?;
    }
    std::fs::rename(&tmp, path)
        .map_err(|e| PorcupineError::Io(format!("rename {}: {e}", path.display())))?;
    Ok(())
}

/// One session's full rewritable state for [`sync_session_file`].
#[derive(Debug, Clone)]
pub struct StoredSessionSnapshot {
    pub info: SessionInfo,
    pub messages: Vec<porcupine_core::Message>,
}

/// Short display prefix for a session id (first 8 chars).
fn short_id(id: &str) -> &str {
    let end = id.char_indices().nth(8).map(|(i, _)| i).unwrap_or(id.len());
    &id[..end]
}

/// Render the hit list as a compact `- <id> [role] title · ts · score` list.
fn render_hits(hits: &[SessionHit], total: usize, sessions: usize, query: &str) -> String {
    if hits.is_empty() {
        return format!(
            "no matches for \"{query}\" across {sessions} session(s). Try fewer or shorter terms."
        );
    }
    let mut out = format!(
        "{total} match(es) for \"{query}\" across {sessions} session(s), showing {}:\n",
        hits.len()
    );
    for hit in hits {
        let title = hit.title.as_deref().unwrap_or("(untitled)");
        let ts = hit.timestamp.as_deref().unwrap_or("-");
        out.push_str(&format!(
            "- {} [{}] {} · {} · {}\n  {}\n",
            short_id(&hit.session_id),
            hit.role,
            title,
            ts,
            hit.score,
            hit.snippet
        ));
    }
    out
}

#[async_trait]
impl ToolTrait for SessionSearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "session_search".to_string(),
            description: "Search every stored session (titles and messages) for a keyword query. \
                          The query is split on whitespace; a hit is a session title or message in \
                          which ALL terms appear as case-insensitive substrings. Results are ranked \
                          by match frequency then recency; each line shows the session id prefix, \
                          role, title, timestamp and a snippet around the match."
                .to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Keywords to search for; all whitespace-separated terms must appear."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_SEARCH_LIMIT,
                        "description": "Maximum number of hits to return (default 10)."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional exact session id to restrict the search to."
                    }
                },
                "required": ["query"]
            }),
            risk: ToolRisk::ReadOnly,
            category: "session".to_string(),
        }
    }

    fn read_only(&self) -> bool {
        true
    }

    async fn execute(
        &self,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> std::result::Result<ToolOutput, PorcupineError> {
        let query = req_str(&args, "session_search", "query")?;
        if query.trim().is_empty() {
            return Ok(ToolOutput::error(
                "session_search: `query` must not be empty",
            ));
        }
        let limit = opt_u64(&args, "limit", DEFAULT_SEARCH_LIMIT as u64)
            .clamp(1, MAX_SEARCH_LIMIT as u64) as usize;
        let only_session = opt_str(&args, "session_id")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let path = self.resolve_path(ctx);
        let (mut hits, _total, session_total) =
            search_session_file(&path, &query, MAX_SEARCH_LIMIT)?;
        if let Some(filter) = &only_session {
            hits.retain(|h| &h.session_id == filter);
        }
        let total = hits.len();
        hits.truncate(limit);

        let content = render_hits(&hits, total, session_total, &query);
        let metadata = serde_json::json!({
            "query": query,
            "limit": limit,
            "total_matches": total,
            "sessions_searched": session_total,
            "hits": hits
                .iter()
                .map(|h| serde_json::json!({
                    "session_id": h.session_id,
                    "session_short": short_id(&h.session_id),
                    "title": h.title,
                    "role": h.role,
                    "timestamp": h.timestamp,
                    "snippet": h.snippet,
                    "score": h.score,
                }))
                .collect::<Vec<_>>(),
        });
        Ok(ToolOutput::ok(content).with_metadata(metadata))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;
    use chrono::{TimeZone, Utc};
    use porcupine_core::{ContentBlock, Message, Role};

    const A: &str = "aaaaaaaa-1111-2222-3333-444444444444";
    const B: &str = "bbbbbbbb-1111-2222-3333-444444444444";
    const C: &str = "cccccccc-1111-2222-3333-444444444444";

    fn ts(secs: u32) -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, secs).unwrap()
    }

    fn info(id: &str, title: Option<&str>, secs: u32) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            title: title.map(|t| t.to_string()),
            cwd: "/w".to_string(),
            model: Some("m".to_string()),
            created_at: ts(secs),
            updated_at: ts(secs),
            head_entry_id: None,
            parent_session_id: None,
            branch_point_entry_id: None,
        }
    }

    fn msg(role: Role, content: Vec<ContentBlock>, secs: u32) -> Message {
        let mut m = Message::new(role, content);
        m.created_at = Some(ts(secs));
        m
    }

    /// Seed a three-session archive with the public writers.
    fn seed_archive(path: &Path) {
        append_session(path, &info(A, Some("rust storage work"), 1)).unwrap();
        append_message(
            path,
            A,
            &msg(
                Role::User,
                vec![ContentBlock::text("how does SQLite WAL mode work?")],
                1,
            ),
        )
        .unwrap();
        append_message(
            path,
            A,
            &msg(
                Role::Assistant,
                vec![ContentBlock::text(
                    "WAL mode lets readers proceed while a writer holds the lock.",
                )],
                1,
            ),
        )
        .unwrap();

        append_session(path, &info(B, Some("tui layout"), 2)).unwrap();
        append_message(
            path,
            B,
            &msg(
                Role::User,
                vec![ContentBlock::text("make the cockpit panel taller")],
                2,
            ),
        )
        .unwrap();
        append_message(
            path,
            B,
            &msg(
                Role::Assistant,
                vec![
                    ContentBlock::text("Done: the panel now uses 12 rows."),
                    ContentBlock::tool_call(
                        "c1",
                        "edit",
                        serde_json::json!({"path": "cockpit.rs"}),
                    ),
                ],
                2,
            ),
        )
        .unwrap();

        append_session(path, &info(C, Some("notes"), 3)).unwrap();
        append_message(
            path,
            C,
            &msg(
                Role::User,
                vec![ContentBlock::text(
                    "remember the zanzibar deployment checklist",
                )],
                3,
            ),
        )
        .unwrap();
    }

    fn temp_archive() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sessions.jsonl");
        seed_archive(&path);
        (dir, path)
    }

    fn ctx(home: &Path) -> ToolContext {
        test_cwd(home).with_home_dir(home)
    }

    async fn call(
        tool: &SessionSearchTool,
        ctx: &ToolContext,
        args: serde_json::Value,
    ) -> ToolOutput {
        tool.execute(args, ctx).await.unwrap()
    }

    #[test]
    fn definition_is_read_only_and_named_session_search() {
        let tool = SessionSearchTool::new();
        let def = tool.definition();
        assert_eq!(def.name, "session_search");
        assert!(def.risk.is_read_only());
        assert_eq!(def.parameters["required"], serde_json::json!(["query"]));
        assert!(tool.read_only());
    }

    #[tokio::test]
    async fn finds_content_hits_across_sessions() {
        let (dir, path) = temp_archive();
        let tool = SessionSearchTool::with_archive_path(path);
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "zanzibar checklist"}),
        )
        .await;

        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("cccccccc"), "{}", out.content);
        assert!(out.content.contains("[user]"), "{}", out.content);
        assert!(out.content.contains("zanzibar"), "{}", out.content);
        let meta = out.metadata.clone().unwrap();
        assert_eq!(meta["total_matches"], 1);
        assert_eq!(meta["sessions_searched"], 3);
        assert_eq!(meta["hits"][0]["session_short"], "cccccccc");
        assert_eq!(meta["hits"][0]["role"], "user");
        assert!(meta["hits"][0]["timestamp"]
            .as_str()
            .unwrap()
            .starts_with("2026-01-01T00:00:03"));
    }

    #[tokio::test]
    async fn reports_title_hits_and_multi_term_matching_requires_every_term() {
        let (dir, path) = temp_archive();
        let tool = SessionSearchTool::with_archive_path(path);

        // "rust storage" only appears in session A's title.
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "rust storage"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.clone().unwrap();
        let hits = meta["hits"].as_array().unwrap().clone();
        assert!(
            hits.iter()
                .any(|h| h["role"] == "title" && h["session_short"] == "aaaaaaaa"),
            "{hits:?}"
        );
        assert!(
            hits.iter().all(|h| h["session_short"] == "aaaaaaaa"),
            "{hits:?}"
        );
        assert!(out.content.contains("[title]"), "{}", out.content);

        // A term that exists in no session yields a clean no-match message.
        let none = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "kwazulu"}),
        )
        .await;
        assert!(!none.is_error);
        assert!(none.content.starts_with("no matches"), "{}", none.content);
        assert!(none.content.contains("3 session(s)"), "{}", none.content);
        assert_eq!(none.metadata.clone().unwrap()["total_matches"], 0);

        // Terms that only occur in different sessions must not match.
        let spread = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "zanzibar cockpit"}),
        )
        .await;
        assert_eq!(spread.metadata.clone().unwrap()["total_matches"], 0);

        // Case-insensitive.
        let upper = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "ZANZIBAR"}),
        )
        .await;
        assert_eq!(upper.metadata.clone().unwrap()["total_matches"], 1);
    }

    #[tokio::test]
    async fn content_match_inside_tool_call_arguments() {
        let (dir, path) = temp_archive();
        let tool = SessionSearchTool::with_archive_path(path);
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "cockpit.rs"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.clone().unwrap();
        assert_eq!(meta["total_matches"], 1);
        assert_eq!(meta["hits"][0]["session_short"], "bbbbbbbb");
        assert_eq!(meta["hits"][0]["role"], "assistant");
    }

    #[tokio::test]
    async fn respects_limit_and_clamps_it() {
        let (dir, path) = temp_archive();
        let tool = SessionSearchTool::with_archive_path(path);
        // "the" appears in several messages of sessions A and B.
        let all = call(&tool, &ctx(dir.path()), serde_json::json!({"query": "the"})).await;
        let total = all.metadata.clone().unwrap()["total_matches"]
            .as_u64()
            .unwrap();
        assert!(total >= 2, "expected several matches, got {total}");
        assert_eq!(
            all.metadata.clone().unwrap()["hits"]
                .as_array()
                .unwrap()
                .len() as u64,
            total
        );

        let one = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "the", "limit": 1}),
        )
        .await;
        let meta = one.metadata.clone().unwrap();
        assert_eq!(meta["hits"].as_array().unwrap().len(), 1);
        assert_eq!(meta["total_matches"], total);
        assert_eq!(meta["limit"], 1);
        // Only one bullet is rendered.
        assert_eq!(one.content.matches("\n- ").count(), 1, "{}", one.content);

        // limit 0 is clamped up to 1 rather than returning nothing.
        let zero = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "the", "limit": 0}),
        )
        .await;
        assert_eq!(
            zero.metadata.clone().unwrap()["hits"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn default_path_uses_home_dir_session_archive() {
        let (dir, _path) = temp_archive();
        let tool = SessionSearchTool::new();
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "zanzibar"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.metadata.clone().unwrap()["total_matches"], 1);

        // A home dir with no archive yet is an empty, non-error search and the
        // search never creates the file.
        let empty = tempfile::tempdir().unwrap();
        let out = call(
            &tool,
            &ctx(empty.path()),
            serde_json::json!({"query": "anything"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.starts_with("no matches"), "{}", out.content);
        assert_eq!(out.metadata.clone().unwrap()["sessions_searched"], 0);
        assert!(!empty.path().join("sessions.jsonl").exists());
    }

    #[tokio::test]
    async fn session_filter_and_empty_query() {
        let (dir, path) = temp_archive();
        let tool = SessionSearchTool::with_archive_path(path);
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "the", "session_id": B}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let hits = out.metadata.clone().unwrap()["hits"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!hits.is_empty());
        for hit in hits {
            assert_eq!(hit["session_short"], "bbbbbbbb");
        }

        let empty = call(&tool, &ctx(dir.path()), serde_json::json!({"query": "   "})).await;
        assert!(empty.is_error);

        let missing = tool
            .execute(serde_json::json!({}), &ctx(dir.path()))
            .await
            .unwrap_err();
        assert_eq!(missing.code(), "tool");
    }

    #[tokio::test]
    async fn search_is_read_only_and_tolerates_corrupt_lines() {
        let (dir, path) = temp_archive();
        let before = std::fs::read(&path).unwrap();
        let tool = SessionSearchTool::with_archive_path(&path);
        let _ = call(&tool, &ctx(dir.path()), serde_json::json!({"query": "wal"})).await;
        assert_eq!(before, std::fs::read(&path).unwrap());

        // A truncated/garbage tail must not break the search.
        {
            let mut f = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            writeln!(f, "{{not json").unwrap();
            writeln!(f).unwrap();
            writeln!(f, "{{\"type\":\"unknown\",\"x\":1}}").unwrap();
        }
        let out = call(
            &tool,
            &ctx(dir.path()),
            serde_json::json!({"query": "zanzibar"}),
        )
        .await;
        assert_eq!(out.metadata.clone().unwrap()["total_matches"], 1);
    }

    #[test]
    fn sync_rewrites_archive_to_the_head_path() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sessions.jsonl");
        let s = info(A, Some("rewound"), 1);
        sync_session_file(
            &path,
            &[StoredSessionSnapshot {
                info: s,
                messages: vec![msg(Role::User, vec![ContentBlock::text("kept message")], 1)],
            }],
        )
        .unwrap();
        let (hits, total, sessions) = search_session_file(&path, "kept", 10).unwrap();
        assert_eq!(total, 1);
        assert_eq!(sessions, 1);
        assert_eq!(hits[0].role, "user");
        let (_hits, total, _) = search_session_file(&path, "dropped", 10).unwrap();
        assert_eq!(total, 0);
        // The archive is valid JSONL again after the rewrite.
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        for line in text.lines() {
            serde_json::from_str::<serde_json::Value>(line).unwrap();
        }
    }

    #[test]
    fn snippet_keeps_the_match_in_view_and_respects_char_boundaries() {
        let long = format!("{} needle {}", "x".repeat(300), "y".repeat(300));
        let snip = snippet_around(&long, &["needle".to_string()]);
        assert!(snip.contains("needle"), "{snip}");
        assert!(snip.starts_with('…') && snip.ends_with('…'));
        assert!(snip.chars().count() <= SNIPPET_RADIUS * 2 + 2);
        // Multi-byte input must not panic or split a character.
        let unicode = "é".repeat(200) + " needle " + &"ü".repeat(200);
        let snip = snippet_around(&unicode, &["needle".to_string()]);
        assert!(snip.contains("needle"));
        assert_eq!(
            query_terms("  Foo foo BAR "),
            vec!["foo".to_string(), "bar".to_string()]
        );
    }
}
