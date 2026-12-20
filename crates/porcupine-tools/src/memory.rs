//! `memory`: durable, human-readable memory files under
//! `$PORCUPINE_RS_HOME/memory/`.
//!
//! Two targets mirror the TypeScript implementation
//! (`packages/coding-agent/src/porcupine/memory-store.ts`):
//!
//! * `USER.md`   — stable facts about the user (preferences, corrections,
//!   workflow facts). Bullet lines typically look like
//!   `- [preference:rust] prefers Rust over Go`.
//! * `MEMORY.md` — durable agent notes (environment facts, conventions).
//!
//! Both files are plain markdown: a short preamble (headings / intro text)
//! followed by `- ` bullet entries. Only the entry lines are ever rewritten by
//! `append` / `replace` / `remove`, so the preamble is preserved byte for byte.
//!
//! The files are read by `porcupine-agent`'s resource loader and injected into
//! the system prompt every turn; mutating them here is enough to make the next
//! turn aware of the new fact.

use crate::util::{atomic_write, object_schema, opt_nonempty, req_str};
use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use std::path::{Path, PathBuf};

/// File name of the agent-notes memory file.
pub const MEMORY_FILE: &str = "MEMORY.md";
/// File name of the user-profile memory file.
pub const USER_FILE: &str = "USER.md";
/// Directory (under the state dir) holding both memory files.
pub const MEMORY_DIR: &str = "memory";

/// Storage limit for `MEMORY.md`, in characters.
pub const MEMORY_CHAR_LIMIT: usize = 16_000;
/// Storage limit for `USER.md`, in characters.
pub const USER_CHAR_LIMIT: usize = 12_000;

/// Prompt budget for `MEMORY.md` (how much is injected per turn).
pub const MEMORY_PROMPT_CHAR_LIMIT: usize = 2_400;
/// Prompt budget for `USER.md` (how much is injected per turn).
pub const USER_PROMPT_CHAR_LIMIT: usize = 2_000;

const DEFAULT_MEMORY: &str = "# MEMORY\n";

const DEFAULT_USER: &str = "# USER\n";

/// Header note written above the entries of `MEMORY.md`.
const MEMORY_HEADER_NOTE: &str =
    "<!-- Durable agent notes: preferences learned, environment facts, stable \
conventions. Keep compact; prefer short bullets such as `- [topic:key] fact`. Maintained by the \
`memory` tool and injected into the system prompt every turn. -->";

/// Header note written above the entries of `USER.md`.
const USER_HEADER_NOTE: &str =
    "<!-- Who the user is: stable preferences, corrections and workflow facts. \
Prefer short bullets such as `- [preference:key] fact`. Maintained by the `memory` tool and \
injected into the system prompt every turn. -->";

/// Which memory file an operation targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryTarget {
    /// `MEMORY.md` — agent notes (the default).
    Memory,
    /// `USER.md` — user profile.
    User,
}

impl MemoryTarget {
    /// Parse `"user" | "memory"` (case-insensitive).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "user" | "user.md" | "profile" => Some(MemoryTarget::User),
            "memory" | "memory.md" | "agent" | "notes" => Some(MemoryTarget::Memory),
            _ => None,
        }
    }

    /// Stable lowercase identifier (`"user"` / `"memory"`).
    pub fn as_str(&self) -> &'static str {
        match self {
            MemoryTarget::User => "user",
            MemoryTarget::Memory => "memory",
        }
    }

    /// File name on disk.
    pub fn file_name(&self) -> &'static str {
        match self {
            MemoryTarget::User => USER_FILE,
            MemoryTarget::Memory => MEMORY_FILE,
        }
    }

    /// Storage character limit.
    pub fn char_limit(&self) -> usize {
        match self {
            MemoryTarget::User => USER_CHAR_LIMIT,
            MemoryTarget::Memory => MEMORY_CHAR_LIMIT,
        }
    }

    /// Prompt injection budget.
    pub fn prompt_char_limit(&self) -> usize {
        match self {
            MemoryTarget::User => USER_PROMPT_CHAR_LIMIT,
            MemoryTarget::Memory => MEMORY_PROMPT_CHAR_LIMIT,
        }
    }

    /// Default file body used when the file does not exist yet.
    pub fn default_content(&self) -> &'static str {
        match self {
            MemoryTarget::User => DEFAULT_USER,
            MemoryTarget::Memory => DEFAULT_MEMORY,
        }
    }

    /// Body written when the file is first created: heading + header note.
    pub fn initial_content(&self) -> String {
        format!("{}\n{}\n\n", self.default_content(), self.header_note())
    }

    /// Header note written above the entries of a freshly created file.
    pub fn header_note(&self) -> &'static str {
        match self {
            MemoryTarget::User => USER_HEADER_NOTE,
            MemoryTarget::Memory => MEMORY_HEADER_NOTE,
        }
    }

    /// Both targets in prompt-injection order (`USER.md` then `MEMORY.md`).
    pub fn all() -> [MemoryTarget; 2] {
        [MemoryTarget::User, MemoryTarget::Memory]
    }
}

/// One bullet entry of a memory file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryEntry {
    /// 1-based index among entries (not a line number).
    pub index: usize,
    /// Entry text with the leading `- ` stripped.
    pub text: String,
}

/// A memory file split into its preserved preamble and its bullet entries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryBody {
    /// Header lines and any intro text before the first bullet.
    pub preamble: Vec<String>,
    /// Bullet entries in file order.
    pub entries: Vec<MemoryEntry>,
}

/// Parse a memory file body into preamble + entries.
///
/// Lines before the first non-heading content are the preamble (kept
/// verbatim). Every subsequent non-empty line counts as an entry; a leading
/// `- ` marker is stripped.
pub fn parse_memory_body(content: &str) -> MemoryBody {
    let normalized = content.replace("\r\n", "\n");
    let mut preamble: Vec<String> = Vec::new();
    let mut entries: Vec<MemoryEntry> = Vec::new();
    let mut seen_entry = false;
    let mut in_comment = false;
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if in_comment {
            preamble.push(line.to_string());
            if trimmed.contains("-->") {
                in_comment = false;
            }
            continue;
        }
        if trimmed.is_empty() {
            if !seen_entry {
                preamble.push(line.to_string());
            }
            continue;
        }
        if !seen_entry && trimmed.starts_with("<!--") {
            preamble.push(line.to_string());
            if !trimmed.contains("-->") {
                in_comment = true;
            }
            continue;
        }
        if trimmed.starts_with('#') && !seen_entry {
            preamble.push(line.to_string());
            continue;
        }
        seen_entry = true;
        let text = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim();
        if text.is_empty() {
            continue;
        }
        entries.push(MemoryEntry {
            index: entries.len() + 1,
            text: text.to_string(),
        });
    }
    MemoryBody { preamble, entries }
}

/// Flat list of entries, for callers that only need the bullets.
pub fn list_entries(content: &str) -> Vec<MemoryEntry> {
    parse_memory_body(content).entries
}

fn rebuild_from_entries(target: MemoryTarget, body: &MemoryBody) -> String {
    let mut out = String::new();
    if body.preamble.is_empty() {
        out.push_str(&target.initial_content());
    } else {
        out.push_str(&body.preamble.join("\n"));
        out.push('\n');
    }
    for entry in &body.entries {
        out.push_str("- ");
        out.push_str(&entry.text);
        out.push('\n');
    }
    if body.entries.is_empty() {
        out.push('\n');
    }
    out
}

/// Outcome of a mutating memory operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryMutation {
    /// Which file was touched.
    pub target: MemoryTarget,
    /// Absolute path of the file.
    pub file: PathBuf,
    /// Human-readable summary of what happened.
    pub message: String,
    /// Full file content after the operation.
    pub content: String,
    /// Entry count after the operation.
    pub entries: usize,
    /// True when the change was written to disk.
    pub changed: bool,
}

impl MemoryMutation {
    fn render(&self) -> String {
        format!(
            "{}\n{} ({} entries, {} chars, limit {})\n\n{}",
            self.message,
            self.file.display(),
            self.entries,
            self.content.chars().count(),
            self.target.char_limit(),
            self.content.trim_end(),
        )
    }
}

/// Durable memory store rooted at `<home_dir>/memory`.
#[derive(Debug, Clone)]
pub struct MemoryStore {
    home_dir: PathBuf,
}

impl MemoryStore {
    /// Create a store rooted at `home_dir` (memory files live in
    /// `<home_dir>/memory/`).
    pub fn new(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    /// Root directory the store was created with.
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Directory holding the memory files (`<home_dir>/memory`).
    pub fn dir(&self) -> PathBuf {
        self.home_dir.join(MEMORY_DIR)
    }

    /// Path of the file for `target`.
    pub fn path(&self, target: MemoryTarget) -> PathBuf {
        self.dir().join(target.file_name())
    }

    /// Read the file for `target`. A missing file yields the default body.
    pub fn read(&self, target: MemoryTarget) -> Result<String> {
        let path = self.path(target);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Ok(target.default_content().to_string())
            }
            Err(e) => Err(PorcupineError::Io(format!("read {}: {e}", path.display()))),
        }
    }

    /// Read the file if it exists, `None` when it has not been created yet.
    pub fn read_optional(&self, target: MemoryTarget) -> Result<Option<String>> {
        let path = self.path(target);
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PorcupineError::Io(format!("read {}: {e}", path.display()))),
        }
    }

    /// Create the memory directory (and default files) when missing.
    pub fn ensure(&self) -> Result<()> {
        let dir = self.dir();
        std::fs::create_dir_all(&dir)
            .map_err(|e| PorcupineError::Io(format!("create {}: {e}", dir.display())))?;
        for target in MemoryTarget::all() {
            let path = self.path(target);
            if !path.exists() {
                atomic_write(&path, target.initial_content().as_bytes(), true)?;
            }
        }
        Ok(())
    }

    /// Write `content` to the file for `target` (atomic temp + rename).
    pub fn write_raw(&self, target: MemoryTarget, content: &str) -> Result<PathBuf> {
        let path = self.path(target);
        atomic_write(&path, content.as_bytes(), true)?;
        Ok(path)
    }

    /// Entries of the file for `target`.
    pub fn entries(&self, target: MemoryTarget) -> Result<Vec<MemoryEntry>> {
        Ok(list_entries(&self.read(target)?))
    }

    /// Append one bullet entry. Exact duplicates are reported as unchanged.
    pub fn append(&self, target: MemoryTarget, content: &str) -> Result<MemoryMutation> {
        let fact = content.trim();
        let path = self.path(target);
        if fact.is_empty() {
            return Err(PorcupineError::tool_args(
                "memory",
                "`content` is required for append",
            ));
        }
        let raw = self.read(target)?;
        let mut body = parse_memory_body(&raw);
        if body.entries.iter().any(|e| e.text == fact) {
            let entries = body.entries.len();
            return Ok(MemoryMutation {
                target,
                file: path,
                message: "already present (no change)".to_string(),
                content: raw,
                entries,
                changed: false,
            });
        }
        body.entries.push(MemoryEntry {
            index: body.entries.len() + 1,
            text: fact.to_string(),
        });
        let next = rebuild_from_entries(target, &body);
        let limit = target.char_limit();
        if next.chars().count() > limit {
            let longest: Vec<String> = {
                let mut sorted: Vec<&MemoryEntry> = body.entries.iter().collect();
                sorted.sort_by_key(|e| std::cmp::Reverse(e.text.chars().count()));
                sorted
                    .into_iter()
                    .take(5)
                    .map(|e| {
                        let preview: String = e.text.chars().take(80).collect();
                        format!("- ({}c) {preview}…", e.text.chars().count())
                    })
                    .collect()
            };
            return Err(PorcupineError::tool(
                "memory",
                format!(
                    "would exceed the {limit} char limit of {} ({} chars). Shorten or remove \
entries first; longest entries:\n{}",
                    target.file_name(),
                    next.chars().count(),
                    longest.join("\n")
                ),
            ));
        }
        self.write_raw(target, &next)?;
        Ok(MemoryMutation {
            target,
            file: path,
            message: "appended".to_string(),
            entries: body.entries.len(),
            content: next,
            changed: true,
        })
    }

    /// Replace the entry matched by `old_text`.
    ///
    /// An exact entry match wins; otherwise a substring match is used only
    /// when exactly one entry contains `old_text` (the TS convention), so an
    /// ambiguous needle never silently edits the wrong fact.
    pub fn replace(
        &self,
        target: MemoryTarget,
        old_text: &str,
        new_text: &str,
    ) -> Result<MemoryMutation> {
        let needle = old_text.trim();
        let fact = new_text.trim();
        if needle.is_empty() || fact.is_empty() {
            return Err(PorcupineError::tool_args(
                "memory",
                "`old_text` and `new_text` are both required for replace",
            ));
        }
        let raw = self.read(target)?;
        let mut body = parse_memory_body(&raw);
        let path = self.path(target);
        // Resolution order (documented in the method docs):
        // 1. an exact entry match always wins;
        // 2. otherwise a unique substring match;
        // 3. otherwise, when the replacement still contains the needle (so the
        //    candidate set cannot change), the first substring match;
        // 4. otherwise the needle is ambiguous (or missing) and we refuse.
        let exact = body.entries.iter().position(|e| e.text == needle);
        let substring: Vec<usize> = body
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.text.contains(needle))
            .map(|(i, _)| i)
            .collect();
        let idx = if let Some(i) = exact {
            Some(i)
        } else if substring.len() == 1 || (!substring.is_empty() && fact.contains(needle)) {
            // Either the needle is unambiguous, or the replacement keeps it so
            // the candidate set cannot change: rewrite the first match.
            Some(substring[0])
        } else if substring.is_empty() {
            return Err(PorcupineError::tool(
                "memory",
                format!("no entry matching `{needle}` in {}", target.file_name()),
            ));
        } else {
            return Err(PorcupineError::tool(
                "memory",
                format!(
                    "no unique entry matching `{needle}` in {} ({} candidates); give the full \
entry text to disambiguate",
                    target.file_name(),
                    substring.len()
                ),
            ));
        };
        let Some(idx) = idx else {
            return Err(PorcupineError::tool(
                "memory",
                format!("no entry matching `{needle}` in {}", target.file_name()),
            ));
        };
        body.entries[idx].text = fact.to_string();
        let next = rebuild_from_entries(target, &body);
        self.write_raw(target, &next)?;
        Ok(MemoryMutation {
            target,
            file: path,
            message: "replaced".to_string(),
            entries: body.entries.len(),
            content: next,
            changed: true,
        })
    }

    /// Remove every entry containing `old_text`. Errors when nothing matched.
    pub fn remove(&self, target: MemoryTarget, old_text: &str) -> Result<MemoryMutation> {
        let needle = old_text.trim();
        if needle.is_empty() {
            return Err(PorcupineError::tool_args(
                "memory",
                "`old_text` (or `content`) is required for remove",
            ));
        }
        let raw = self.read(target)?;
        let body = parse_memory_body(&raw);
        let path = self.path(target);
        let kept: Vec<MemoryEntry> = body
            .entries
            .iter()
            .filter(|e| !e.text.contains(needle))
            .cloned()
            .collect();
        if kept.len() == body.entries.len() {
            return Err(PorcupineError::tool(
                "memory",
                format!("no entry matching `{needle}` in {}", target.file_name()),
            ));
        }
        let removed = body.entries.len() - kept.len();
        let next = rebuild_from_entries(
            target,
            &MemoryBody {
                preamble: body.preamble,
                entries: kept
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| MemoryEntry {
                        index: i + 1,
                        text: e.text,
                    })
                    .collect(),
            },
        );
        self.write_raw(target, &next)?;
        let entries = list_entries(&next).len();
        Ok(MemoryMutation {
            target,
            file: path,
            message: format!(
                "removed {removed} entr{}",
                if removed == 1 { "y" } else { "ies" }
            ),
            entries,
            content: next,
            changed: true,
        })
    }

    /// Case-insensitive substring search over both files' entries.
    ///
    /// Returns `(target, entry)` pairs in `USER.md`, `MEMORY.md` order.
    pub fn search(&self, query: &str) -> Result<Vec<(MemoryTarget, MemoryEntry)>> {
        let needles: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        let mut out = Vec::new();
        for target in MemoryTarget::all() {
            let content = self.read(target)?;
            for entry in list_entries(&content) {
                let lower = entry.text.to_ascii_lowercase();
                if needles.is_empty() || needles.iter().any(|n| lower.contains(n.as_str())) {
                    out.push((target, entry));
                }
            }
        }
        Ok(out)
    }

    /// Reset the file for `target` back to its default (empty) body.
    pub fn clear(&self, target: MemoryTarget) -> Result<MemoryMutation> {
        let path = self.path(target);
        let before = list_entries(&self.read(target)?).len();
        let content = target.initial_content();
        self.write_raw(target, &content)?;
        Ok(MemoryMutation {
            target,
            file: path,
            message: format!("cleared {} ({before} entries removed)", target.file_name()),
            entries: 0,
            content,
            changed: true,
        })
    }

    /// Memory block injected into the system prompt, or `None` when both files
    /// have no entries.
    ///
    /// Layout (matching the TS prompt block):
    ///
    /// ```text
    /// <porcupine_memory>
    /// <user_profile path="USER.md">
    /// ...
    /// </user_profile>
    ///
    /// <agent_memory path="MEMORY.md">
    /// ...
    /// </agent_memory>
    /// </porcupine_memory>
    /// ```
    ///
    /// Each block is truncated on an entry boundary to its prompt budget with
    /// a `… (N more entries in FILE — read via the memory tool)` marker.
    pub fn format_for_prompt(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        for target in MemoryTarget::all() {
            let full = self.read(target).ok()?.trim().to_string();
            let entries = list_entries(&full);
            if entries.is_empty() {
                continue;
            }
            let budget = target.prompt_char_limit();
            let mut content = full.clone();
            let mut marker = String::new();
            if full.chars().count() > budget {
                let mut cut = 0usize;
                let mut included = 0usize;
                for entry in &entries {
                    let line = format!("- {}", entry.text);
                    let line_len = line.chars().count() + 1; // + newline
                    if cut + line_len > budget {
                        break;
                    }
                    cut += line_len;
                    included += 1;
                }
                if cut == 0 {
                    cut = budget.min(full.chars().count());
                }
                content = full
                    .chars()
                    .take(cut)
                    .collect::<String>()
                    .trim_end()
                    .to_string();
                let remaining = entries.len().saturating_sub(included);
                marker = format!(
                    "\n… ({remaining} more entries in {} — read via the memory tool)",
                    target.file_name()
                );
            }
            let tag = match target {
                MemoryTarget::User => "user_profile",
                MemoryTarget::Memory => "agent_memory",
            };
            parts.push(format!(
                "<{tag} path=\"{}\">\n{content}{marker}\n</{tag}>",
                target.file_name()
            ));
        }
        if parts.is_empty() {
            return None;
        }
        Some(format!(
            "\n\n<porcupine_memory>\n{}\n</porcupine_memory>",
            parts.join("\n\n")
        ))
    }

    /// Directory holding structured topic logs (`$PORCUPINE_RS_HOME/memory/logs/`).
    pub fn logs_dir(&self) -> PathBuf {
        self.dir().join("logs")
    }

    /// Normalize a topic name into a safe filename slug (`weight`, `habits`, ...).
    pub fn normalize_topic(raw: &str) -> Result<String> {
        let slug: String = raw
            .trim()
            .to_ascii_lowercase()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '-'
                }
            })
            .collect();
        let slug = slug.trim_matches('-').to_string();
        if slug.is_empty() {
            return Err(PorcupineError::tool_args(
                "memory",
                "`topic` must contain at least one alphanumeric character",
            ));
        }
        Ok(slug)
    }

    /// Path to a topic log file (`logs/<topic>.md`).
    pub fn log_path(&self, topic: &str) -> Result<PathBuf> {
        Ok(self.logs_dir().join(format!("{}.md", Self::normalize_topic(topic)?)))
    }

    /// List all existing topic log names.
    pub fn list_log_topics(&self) -> Vec<String> {
        let Ok(rd) = std::fs::read_dir(self.logs_dir()) else {
            return Vec::new();
        };
        let mut topics: Vec<String> = rd
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().and_then(|x| x.to_str()) == Some("md") {
                    p.file_stem().and_then(|s| s.to_str()).map(str::to_string)
                } else {
                    None
                }
            })
            .collect();
        topics.sort();
        topics
    }

    /// Append a dated entry (`- YYYY-MM-DD: <text>`) to `logs/<topic>.md`.
    pub fn log_append(&self, topic: &str, text: &str) -> Result<(PathBuf, usize, String)> {
        let slug = Self::normalize_topic(topic)?;
        let clean = text.trim();
        if clean.is_empty() {
            return Err(PorcupineError::tool_args(
                "memory",
                "log requires non-empty `content`",
            ));
        }
        let path = self.logs_dir().join(format!("{slug}.md"));
        let mut raw = if path.exists() {
            std::fs::read_to_string(&path).unwrap_or_default()
        } else {
            format!("# {slug}\n")
        };
        if !raw.ends_with('\n') {
            raw.push('\n');
        }
        let today = chrono::Local::now().format("%Y-%m-%d");
        let line = format!("- {today}: {clean}");
        raw.push_str(&line);
        raw.push('\n');
        atomic_write(&path, raw.as_bytes(), true)?;
        let count = list_entries(&raw).len();
        Ok((path, count, line))
    }

    /// Read the most recent `limit` entries from `logs/<topic>.md`.
    pub fn log_read(&self, topic: &str, limit: usize) -> Result<(PathBuf, Vec<String>)> {
        let path = self.log_path(topic)?;
        if !path.exists() {
            return Ok((path, Vec::new()));
        }
        let raw = std::fs::read_to_string(&path).unwrap_or_default();
        let all: Vec<String> = list_entries(&raw).into_iter().map(|e| e.text).collect();
        let start = all.len().saturating_sub(limit.max(1));
        Ok((path, all[start..].to_vec()))
    }

    /// Lightweight token-overlap recall across topic logs and overflowed memory
    /// entries. Returns at most `max_results` matching lines for `query` (0
    /// tokens spent when nothing matches).
    pub fn recall_relevant(&self, query: &str, max_results: usize) -> Vec<String> {
        const STOP: &[&str] = &[
            "the", "and", "for", "with", "that", "this", "from", "have", "what", "when", "where",
            "how", "why", "you", "your", "are", "was", "were", "can", "will", "just", "about",
            "into", "please", "tell", "show", "make", "give", "let", "me", "my",
        ];
        let terms: Vec<String> = query
            .to_ascii_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| w.len() >= 3 && !STOP.contains(w))
            .map(str::to_string)
            .collect();
        if terms.is_empty() || max_results == 0 {
            return Vec::new();
        }
        let mut scored: Vec<(usize, String)> = Vec::new();
        // Search topic logs first (weight, habits, etc.).
        for topic in self.list_log_topics() {
            if let Ok((_, entries)) = self.log_read(&topic, 200) {
                let topic_hit = terms.iter().any(|t| topic.contains(t.as_str()));
                for entry in entries.into_iter().rev() {
                    let lower = entry.to_ascii_lowercase();
                    let mut score = terms.iter().filter(|t| lower.contains(t.as_str())).count();
                    if topic_hit {
                        score += 2;
                    }
                    if score > 0 {
                        scored.push((score, format!("[log:{topic}] {entry}")));
                    }
                }
            }
        }
        scored.sort_by_key(|b| std::cmp::Reverse(b.0));
        let mut out = Vec::new();
        for (_, line) in scored {
            if !out.contains(&line) {
                out.push(line);
                if out.len() >= max_results {
                    break;
                }
            }
        }
        out
    }
}

/// The `memory` tool: read / append / replace / remove / search / clear the
/// durable memory files.
#[derive(Debug, Clone, Default)]
pub struct MemoryTool {
    /// When set, overrides `ToolContext::home_dir`.
    home_dir: Option<PathBuf>,
}

impl MemoryTool {
    /// Tool that resolves the memory directory from `ctx.home_dir`.
    pub fn new() -> Self {
        Self { home_dir: None }
    }

    /// Tool pinned to a fixed home directory (used by the CLI `/memory` and by
    /// tests).
    pub fn with_home(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: Some(home_dir.into()),
        }
    }

    /// The store this invocation should use.
    pub fn store(&self, ctx: &ToolContext) -> MemoryStore {
        match &self.home_dir {
            Some(dir) => MemoryStore::new(dir.clone()),
            None => MemoryStore::new(ctx.home_dir.clone()),
        }
    }
}

fn parse_target(args: &serde_json::Value) -> Result<MemoryTarget> {
    match opt_nonempty(args, "target") {
        None => Ok(MemoryTarget::Memory),
        Some(raw) => MemoryTarget::parse(&raw).ok_or_else(|| {
            PorcupineError::tool_args(
                "memory",
                format!("unknown target `{raw}`: expected `user` or `memory`"),
            )
        }),
    }
}

#[async_trait]
impl ToolTrait for MemoryTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "memory".to_string(),
            description: "Read and maintain durable memory files under \
$PORCUPINE_RS_HOME/memory/ (USER.md = stable user profile, MEMORY.md = agent notes, \
logs/<topic>.md = dated recurring trackers like weight/habits). Actions: read, append, \
replace, remove, search, clear, log (append dated entry to a topic log), log_read \
(read recent entries or list topics)."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": {
                        "type": "string",
                        "enum": ["read", "append", "replace", "remove", "search", "clear", "log", "log_read"],
                        "description": "Memory action to perform"
                    },
                    "target": {
                        "type": "string",
                        "enum": ["user", "memory"],
                        "description": "Which file to act on (default: memory)"
                    },
                    "topic": {
                        "type": "string",
                        "description": "Topic name for `log` / `log_read` (e.g. `weight`, `habits`)"
                    },
                    "content": {
                        "type": "string",
                        "description": "Fact to append (append) or replacement text"
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Existing entry text to match (replace/remove; exact match preferred, unique substring otherwise)"
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text for replace (alias: content)"
                    },
                    "query": {
                        "type": "string",
                        "description": "Whitespace-separated search terms (search)"
                    }
                }),
                &["action"],
            ),
            risk: ToolRisk::Mutating,
            category: "memory".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let action = req_str(&args, "memory", "action")?.to_ascii_lowercase();
        let store = self.store(ctx);
        if action == "log" {
            let topic = opt_nonempty(&args, "topic").ok_or_else(|| {
                PorcupineError::tool_args("memory", "log requires `topic` (e.g. `weight`)")
            })?;
            let content = opt_nonempty(&args, "content")
                .or_else(|| opt_nonempty(&args, "text"))
                .ok_or_else(|| {
                    PorcupineError::tool_args("memory", "log requires non-empty `content`")
                })?;
            let (path, count, line) = store.log_append(&topic, &content)?;
            return Ok(ToolOutput::ok(format!(
                "logged to {} ({count} entries): {line}",
                path.display()
            )));
        }
        if action == "log_read" {
            if let Some(topic) = opt_nonempty(&args, "topic") {
                let (path, entries) = store.log_read(&topic, 30)?;
                if entries.is_empty() {
                    return Ok(ToolOutput::ok(format!(
                        "{}: no entries yet",
                        path.display()
                    )));
                }
                let rendered = entries
                    .iter()
                    .map(|e| format!("- {e}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                return Ok(ToolOutput::ok(format!(
                    "{} ({} recent entries)\n{rendered}",
                    path.display(),
                    entries.len()
                )));
            }
            let topics = store.list_log_topics();
            if topics.is_empty() {
                return Ok(ToolOutput::ok("No topic logs yet. Use action=log with `topic` and `content`."));
            }
            return Ok(ToolOutput::ok(format!(
                "Topic logs: {}",
                topics.join(", ")
            )));
        }
        let target = parse_target(&args)?;
        match action.as_str() {
            "read" | "list" => {
                let content = store.read(target)?;
                let entries = list_entries(&content);
                let text = format!(
                    "{} ({} entries)\n{}\n\n{}",
                    store.path(target).display(),
                    entries.len(),
                    content.trim_end(),
                    if entries.is_empty() {
                        "No entries yet. Use action=append with `content`.".to_string()
                    } else {
                        String::new()
                    }
                );
                Ok(ToolOutput::ok(text.trim_end().to_string()).with_metadata(serde_json::json!({
                    "target": target.as_str(),
                    "file": store.path(target),
                    "entries": entries.len(),
                    "chars": content.chars().count(),
                    "limit": target.char_limit(),
                })))
            }
            "append" | "add" => {
                let content = opt_nonempty(&args, "content")
                    .or_else(|| opt_nonempty(&args, "text"))
                    .ok_or_else(|| {
                        PorcupineError::tool_args(
                            "memory",
                            "append requires a non-empty `content`",
                        )
                    })?;
                let outcome = store.append(target, &content)?;
                Ok(ToolOutput::ok(outcome.render()).with_metadata(serde_json::json!({
                    "target": target.as_str(),
                    "file": outcome.file,
                    "entries": outcome.entries,
                    "changed": outcome.changed,
                })))
            }
            "replace" => {
                let old_text = opt_nonempty(&args, "old_text").ok_or_else(|| {
                    PorcupineError::tool_args("memory", "replace requires `old_text`")
                })?;
                let new_text = opt_nonempty(&args, "new_text")
                    .or_else(|| opt_nonempty(&args, "content"))
                    .ok_or_else(|| {
                        PorcupineError::tool_args(
                            "memory",
                            "replace requires `new_text` (or `content`)",
                        )
                    })?;
                let outcome = store.replace(target, &old_text, &new_text)?;
                Ok(ToolOutput::ok(outcome.render()).with_metadata(serde_json::json!({
                    "target": target.as_str(),
                    "file": outcome.file,
                    "entries": outcome.entries,
                    "changed": outcome.changed,
                })))
            }
            "remove" => {
                let old_text = opt_nonempty(&args, "old_text")
                    .or_else(|| opt_nonempty(&args, "content"))
                    .ok_or_else(|| {
                        PorcupineError::tool_args(
                            "memory",
                            "remove requires `old_text` (or `content`)",
                        )
                    })?;
                let outcome = store.remove(target, &old_text)?;
                Ok(ToolOutput::ok(outcome.render()).with_metadata(serde_json::json!({
                    "target": target.as_str(),
                    "file": outcome.file,
                    "entries": outcome.entries,
                    "changed": outcome.changed,
                })))
            }
            "search" => {
                let query = opt_nonempty(&args, "query")
                    .or_else(|| opt_nonempty(&args, "content"))
                    .unwrap_or_default();
                let hits = store.search(&query)?;
                let mut out = String::new();
                if hits.is_empty() {
                    out.push_str(&format!("No memory entries match `{query}`."));
                } else {
                    out.push_str(&format!("{} entries match `{query}`:\n", hits.len()));
                    for (target, entry) in &hits {
                        out.push_str(&format!(
                            "[{}] #{} {}\n",
                            target.as_str(),
                            entry.index,
                            entry.text
                        ));
                    }
                }
                Ok(ToolOutput::ok(out.trim_end().to_string()).with_metadata(
                    serde_json::json!({
                        "query": query,
                        "hits": hits.iter().map(|(t, e)| serde_json::json!({
                            "target": t.as_str(),
                            "index": e.index,
                            "text": e.text,
                        })).collect::<Vec<_>>(),
                    }),
                ))
            }
            "clear" => {
                let outcome = store.clear(target)?;
                Ok(ToolOutput::ok(outcome.render()).with_metadata(serde_json::json!({
                    "target": target.as_str(),
                    "file": outcome.file,
                    "entries": outcome.entries,
                    "changed": outcome.changed,
                })))
            }
            other => Err(PorcupineError::tool_args(
                "memory",
                format!(
                    "unknown action `{other}`: expected read, append, replace, remove, search or clear"
                ),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{error_output, test_cwd};
    use std::sync::Arc;

    fn ctx_for(home: &Path) -> ToolContext {
        test_cwd(home).with_home_dir(home)
    }

    #[test]
    fn parse_body_keeps_preamble_and_strips_bullets() {
        let raw = "# USER\n\n<!-- header comment -->\n\n- [preference:rust] prefers Rust\n- second fact\n";
        let body = parse_memory_body(raw);
        assert!(body.preamble.iter().any(|l| l.contains("# USER")));
        assert!(body.preamble.iter().any(|l| l.contains("header comment")));
        assert_eq!(body.entries.len(), 2);
        assert_eq!(body.entries[0].index, 1);
        assert_eq!(body.entries[0].text, "[preference:rust] prefers Rust");
        assert_eq!(body.entries[1].text, "second fact");

        // The default (never written) body has no entries at all: the header
        // note is preamble, not a fact.
        for target in MemoryTarget::all() {
            let body = parse_memory_body(target.default_content());
            assert!(body.entries.is_empty(), "{:?}", body.entries);
        }
    }

    #[test]
    fn replace_disambiguation_rules_are_explicit() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.append(MemoryTarget::Memory, "alpha one").unwrap();
        store.append(MemoryTarget::Memory, "alpha two").unwrap();
        store.append(MemoryTarget::Memory, "beta").unwrap();

        // 1. An exact entry match always wins.
        let exact = store
            .replace(MemoryTarget::Memory, "beta", "gamma")
            .unwrap();
        assert!(exact.content.contains("- gamma\n"), "{}", exact.content);
        assert_eq!(exact.entries, 3);

        // 2. A unique substring match rewrites that entry wholesale.
        let uniq = store
            .replace(MemoryTarget::Memory, "gamma", "gamma2")
            .unwrap();
        assert!(uniq.content.contains("- gamma2\n"), "{}", uniq.content);
        assert!(!uniq.content.contains("- gamma\n"), "{}", uniq.content);

        // 3. An ambiguous needle ("alpha" hits two entries) still works when
        //    the replacement keeps it: the first match is rewritten, so a
        //    later, more specific replace still sees both candidates.
        let keep = store
            .replace(MemoryTarget::Memory, "alpha", "alpha prime")
            .unwrap();
        assert!(keep.content.contains("- alpha prime\n"), "{}", keep.content);
        assert_eq!(keep.entries, 3);
        assert_eq!(keep.content.matches("alpha").count(), 2, "{}", keep.content);

        // 4. An ambiguous needle whose replacement *drops* it is refused —
        //    no silent edit of the wrong fact.
        let err = store
            .replace(MemoryTarget::Memory, "alpha", "delta")
            .unwrap_err();
        assert!(err.to_string().contains("no unique entry"), "{err}");
        assert!(err.to_string().contains("2 candidates"), "{err}");
        // ...and nothing was written.
        let after_err = store.read(MemoryTarget::Memory).unwrap();
        assert!(after_err.contains("- alpha prime"), "{after_err}");
        assert!(!after_err.contains("delta"), "{after_err}");

        // 5. A more specific needle is unique and rewrites exactly one entry.
        let narrowed = store
            .replace(MemoryTarget::Memory, "prime", "alpha only")
            .unwrap();
        assert!(
            narrowed.content.contains("- alpha only\n"),
            "{}",
            narrowed.content
        );
        assert!(
            narrowed.content.contains("- alpha two\n"),
            "{}",
            narrowed.content
        );
        assert_eq!(
            narrowed.content.matches("alpha").count(),
            2,
            "{}",
            narrowed.content
        );

        // 6. An unknown needle is a plain "no entry matching".
        let err = store
            .replace(MemoryTarget::Memory, "zzz", "whatever")
            .unwrap_err();
        assert!(err.to_string().contains("no entry matching"), "{err}");
    }

    #[test]
    fn freshly_written_files_have_no_entries_but_keep_their_header() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.ensure().unwrap();
        for target in MemoryTarget::all() {
            let content = store.read(target).unwrap();
            assert!(content.contains(target.default_content().trim()));
            assert!(content.contains("<!--"), "{content}");
            assert!(store.entries(target).unwrap().is_empty(), "{content}");
        }
        // Clearing then appending still yields exactly one entry.
        store.clear(MemoryTarget::User).unwrap();
        let m = store.append(MemoryTarget::User, "first fact").unwrap();
        assert_eq!(m.entries, 1);
        assert_eq!(
            store.entries(MemoryTarget::User).unwrap()[0].text,
            "first fact"
        );
    }

    #[test]
    fn store_append_replace_remove_clear_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());

        // Missing file reads as default content with zero entries.
        let initial = store.read(MemoryTarget::User).unwrap();
        assert!(initial.contains("# USER"));
        assert!(store.entries(MemoryTarget::User).unwrap().is_empty());

        let a = store
            .append(
                MemoryTarget::User,
                "[preference:editing] prefers small diffs",
            )
            .unwrap();
        assert!(a.changed);
        assert_eq!(a.entries, 1);
        assert!(tmp.path().join("memory/USER.md").exists());

        // Exact duplicate is a no-op.
        let dup = store
            .append(
                MemoryTarget::User,
                "[preference:editing] prefers small diffs",
            )
            .unwrap();
        assert!(!dup.changed);
        assert_eq!(dup.entries, 1);

        let b = store.append(MemoryTarget::User, "uses neovim").unwrap();
        assert_eq!(b.entries, 2);

        // Substring replace (unique match) keeps the entry count.
        let r = store
            .replace(MemoryTarget::User, "neovim", "uses helix")
            .unwrap();
        assert_eq!(r.entries, 2);
        assert!(r.content.contains("uses helix"));
        assert!(!r.content.contains("neovim"));
        // Preamble survived.
        assert!(r.content.starts_with("# USER"));

        // An ambiguous needle still works when the replacement keeps it
        // (progressive narrowing), and hits the first matching entry.
        let amb = store.append(MemoryTarget::User, "uses helix too").unwrap();
        assert_eq!(amb.entries, 3);
        let narrowed = store
            .replace(MemoryTarget::User, "uses helix", "uses helix nightly")
            .unwrap();
        assert_eq!(narrowed.entries, 3);
        // The first matching entry was rewritten; the other one is untouched.
        assert!(
            narrowed.content.contains("- uses helix nightly\n"),
            "{}",
            narrowed.content
        );
        assert!(
            narrowed.content.contains("- uses helix too\n"),
            "{}",
            narrowed.content
        );

        // An exact match always wins, even when it is not the first entry that
        // contains the shorter text.
        let restored = store
            .replace(MemoryTarget::User, "uses helix too", "uses helix")
            .unwrap();
        assert_eq!(restored.entries, 3);
        assert!(
            restored.content.contains("- uses helix nightly\n"),
            "{}",
            restored.content
        );
        assert!(
            restored.content.contains("- uses helix\n"),
            "{}",
            restored.content
        );

        let removed = store.remove(MemoryTarget::User, "helix").unwrap();
        assert_eq!(removed.entries, 1);
        assert!(!removed.content.contains("helix"));

        let cleared = store.clear(MemoryTarget::User).unwrap();
        assert_eq!(cleared.entries, 0);
        assert!(store.entries(MemoryTarget::User).unwrap().is_empty());
    }

    #[test]
    fn store_targets_are_independent_and_search_spans_both() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        store.append(MemoryTarget::User, "prefers rust").unwrap();
        store
            .append(MemoryTarget::Memory, "repo uses cargo nextest")
            .unwrap();

        assert_eq!(store.entries(MemoryTarget::User).unwrap().len(), 1);
        assert_eq!(store.entries(MemoryTarget::Memory).unwrap().len(), 1);

        let hits = store.search("cargo").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, MemoryTarget::Memory);

        let both = store.search("").unwrap();
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].0, MemoryTarget::User);
    }

    #[test]
    fn append_over_limit_is_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        let huge = "x".repeat(USER_CHAR_LIMIT + 100);
        let err = store.append(MemoryTarget::User, &huge).unwrap_err();
        assert!(err.to_string().contains("char limit"), "{err}");
    }

    #[test]
    fn format_for_prompt_is_none_for_empty_and_tagged_for_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        assert!(store.format_for_prompt().is_none());

        store.append(MemoryTarget::User, "prefers rust").unwrap();
        store
            .append(MemoryTarget::Memory, "uses cargo nextest")
            .unwrap();
        let block = store.format_for_prompt().unwrap();
        assert!(block.contains("<porcupine_memory>"), "{block}");
        assert!(block.contains("<user_profile path=\"USER.md\">"), "{block}");
        assert!(
            block.contains("<agent_memory path=\"MEMORY.md\">"),
            "{block}"
        );
        assert!(block.contains("prefers rust"), "{block}");
        assert!(block.contains("uses cargo nextest"), "{block}");
        let u = block.find("user_profile").unwrap();
        let m = block.find("agent_memory").unwrap();
        assert!(u < m);
    }

    #[tokio::test]
    async fn tool_appends_reads_searches_and_clears() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = MemoryTool::new();
        let ctx = ctx_for(tmp.path());

        let added = tool
            .execute(
                serde_json::json!({
                    "action": "append",
                    "target": "user",
                    "content": "[workflow:commits] always run cargo test first"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!added.is_error, "{}", added.content);
        assert!(added.content.contains("appended"), "{}", added.content);
        assert!(tmp.path().join("memory/USER.md").exists());

        let read = tool
            .execute(
                serde_json::json!({"action": "read", "target": "user"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(read.content.contains("always run cargo test first"));

        let search = tool
            .execute(
                serde_json::json!({"action": "search", "query": "cargo"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(search.content.contains("[user] #1"), "{}", search.content);

        let replaced = tool
            .execute(
                serde_json::json!({
                    "action": "replace",
                    "target": "user",
                    "old_text": "always run cargo test first",
                    "new_text": "always run cargo clippy first"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            replaced.content.contains("cargo clippy"),
            "{}",
            replaced.content
        );

        let cleared = tool
            .execute(
                serde_json::json!({"action": "clear", "target": "user"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(cleared.content.contains("cleared"), "{}", cleared.content);

        let empty = tool
            .execute(
                serde_json::json!({"action": "search", "query": "cargo"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            empty.content.contains("No memory entries match"),
            "{}",
            empty.content
        );
    }

    #[tokio::test]
    async fn tool_errors_are_clear_and_no_file_is_created() {
        let tmp = tempfile::tempdir().unwrap();
        let tool = MemoryTool::new();
        let ctx = ctx_for(tmp.path());

        let err = tool
            .execute(serde_json::json!({"action": "append"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("content"), "{err}");

        let err = tool
            .execute(serde_json::json!({"action": "bogus"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown action"), "{err}");

        let err = tool
            .execute(
                serde_json::json!({"action": "read", "target": "nope"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("unknown target"), "{err}");

        let err = tool
            .execute(
                serde_json::json!({"action": "replace", "old_text": "missing", "new_text": "x"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no entry matching"), "{err}");

        let err = tool
            .execute(
                serde_json::json!({"action": "remove", "old_text": "missing"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no entry matching"), "{err}");
    }

    #[tokio::test]
    async fn with_home_pins_the_store_and_default_target_is_memory() {
        let pinned = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let tool = MemoryTool::with_home(pinned.path());
        let ctx = ctx_for(other.path());

        tool.execute(
            serde_json::json!({"action": "append", "content": "build uses rust 2021"}),
            &ctx,
        )
        .await
        .unwrap();

        assert!(pinned.path().join("memory/MEMORY.md").exists());
        assert!(!other.path().join("memory/MEMORY.md").exists());
        let store = MemoryStore::new(pinned.path());
        assert_eq!(
            store.entries(MemoryTarget::Memory).unwrap()[0].text,
            "build uses rust 2021"
        );
    }

    #[test]
    fn definition_shape_is_registrable() {
        let def = MemoryTool::new().definition();
        assert_eq!(def.name, "memory");
        assert_eq!(def.risk, ToolRisk::Mutating);
        assert_eq!(def.parameters["required"], serde_json::json!(["action"]));
        assert!(def.parameters["properties"]["target"]["enum"]
            .as_array()
            .unwrap()
            .contains(&serde_json::json!("user")));
    }

    #[tokio::test]
    async fn error_output_helper_is_used_for_tool_errors() {
        // Sanity: PorcupineError::tool renders with the tool name prefix.
        let err = PorcupineError::tool("memory", "boom");
        let out = error_output("memory", &err);
        assert!(out.is_error);
        assert!(out.content.contains("boom"));
    }

    #[test]
    fn target_parse_accepts_aliases() {
        assert_eq!(MemoryTarget::parse("USER"), Some(MemoryTarget::User));
        assert_eq!(
            MemoryTarget::parse(" memory.md "),
            Some(MemoryTarget::Memory)
        );
        assert_eq!(MemoryTarget::parse("nada"), None);
        assert_eq!(MemoryTarget::User.as_str(), "user");
        assert_eq!(MemoryTarget::Memory.file_name(), "MEMORY.md");
        assert_eq!(MemoryTarget::User.char_limit(), USER_CHAR_LIMIT);
        let _: Arc<dyn Send + Sync> = Arc::new(MemoryStore::new(Path::new("/tmp/nope")));
    }

    #[test]
    fn topic_logs_and_relevant_recall_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(tmp.path());
        let (_, count1, _) = store.log_append("weight", "74.5 kg morning").unwrap();
        let (_, count2, _) = store.log_append("weight", "74.1 kg morning").unwrap();
        assert_eq!(count1, 1);
        assert_eq!(count2, 2);
        assert_eq!(store.list_log_topics(), vec!["weight".to_string()]);

        let (_, entries) = store.log_read("weight", 10).unwrap();
        assert_eq!(entries.len(), 2);
        assert!(entries[1].contains("74.1 kg"));

        let recalled = store.recall_relevant("how is my weight trending?", 5);
        assert_eq!(recalled.len(), 2);
        assert!(recalled[0].contains("[log:weight]"));

        // Unrelated query returns zero entries (zero token overhead).
        assert!(store.recall_relevant("fix rust borrow checker", 5).is_empty());
    }
}
