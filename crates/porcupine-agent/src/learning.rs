//! Durable learning store: `<home_dir>/memory/LEARNING.md`.
//!
//! The store mirrors `crates/porcupine-tools/src/memory.rs` (and the
//! TypeScript `packages/coding-agent/src/porcupine/learning-store.ts`):
//! a plain markdown file with a short preamble and one bullet per learned
//! fact, written as
//!
//! ```text
//! - [category:key] fact text
//! ```
//!
//! Only the bullet lines are ever rewritten by [`LearningStore::append`] /
//! [`LearningStore::clear`], so a hand-written preamble survives byte for
//! byte. Parsing is deliberately lenient: a bullet without a bracketed prefix
//! is still a valid entry (category `general`, key derived from the text),
//! and a missing file reads as "no learnings yet" rather than an error.
//!
//! `append` dedupes on `(category, key)`: re-appending the same key replaces
//! the existing line in place, so the file stays compact and ordered by first
//! insertion.

use porcupine_core::{PorcupineError, Result};
use std::path::{Path, PathBuf};

/// Directory (under the state dir) holding the learning file.
pub const LEARNING_DIR: &str = "memory";
/// File name of the learning store.
pub const LEARNING_FILE: &str = "LEARNING.md";
/// Heading written at the top of the file when it is first created.
pub const LEARNING_HEADING: &str = "# LEARNING";
/// Header note written above the entries of a freshly created file.
pub const LEARNING_HEADER_NOTE: &str =
    "<!-- Durable lessons learned: what worked, what failed, and the facts worth \
reusing next time. One bullet per lesson: `- [category:key] fact`. Maintained by the learning \
store; entries are replaced in place when the same category:key is appended again. -->";
/// Category used for entries that carry no `[category:key]` prefix.
pub const DEFAULT_CATEGORY: &str = "general";
/// Character cap on a stored entry's text (longer text is truncated with an
/// ellipsis marker so a runaway entry cannot bloat the file).
pub const MAX_ENTRY_CHARS: usize = 600;

/// One bullet entry of the learning store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LearningEntry {
    /// 1-based position among entries (not a line number).
    pub index: usize,
    /// Grouping category (`general` when the line had no prefix).
    pub category: String,
    /// Dedupe key, unique within a category.
    pub key: String,
    /// Fact text, without the leading bullet or `[category:key]` prefix.
    pub text: String,
}

impl LearningEntry {
    /// The bullet line as stored on disk: `- [category:key] text`.
    pub fn render(&self) -> String {
        format!("- [{}:{}] {}", self.category, self.key, self.text)
    }
}

/// Parse a learning file body into `(preamble, entries)`.
///
/// Lines before the first entry (headings, comments, blank lines) are the
/// preamble and are preserved verbatim. Every later non-empty line is an
/// entry; a leading `- ` marker and an optional `[category:key]` prefix are
/// stripped from the text.
pub fn parse_learning_body(content: &str) -> (Vec<String>, Vec<LearningEntry>) {
    let normalized = content.replace("\r\n", "\n");
    let mut preamble: Vec<String> = Vec::new();
    let mut entries: Vec<LearningEntry> = Vec::new();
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
        let raw = trimmed.strip_prefix("- ").unwrap_or(trimmed).trim();
        if raw.is_empty() {
            continue;
        }
        let (category, key, text) = split_prefix(raw);
        entries.push(LearningEntry {
            index: entries.len() + 1,
            category,
            key,
            text,
        });
    }
    (preamble, entries)
}

/// Split `[category:key] rest` into its parts. A line without the prefix
/// yields `general` plus a slug derived from the text.
fn split_prefix(raw: &str) -> (String, String, String) {
    if let Some(rest) = raw.strip_prefix('[') {
        if let Some(end) = rest.find(']') {
            let tag = &rest[..end];
            let body = rest[end + 1..].trim();
            if let Some((cat, key)) = tag.split_once(':') {
                let cat = normalize_tag(cat);
                let key = normalize_tag(key);
                if !cat.is_empty() && !key.is_empty() && !body.is_empty() {
                    return (cat, key, body.to_string());
                }
            }
        }
    }
    let text = raw.to_string();
    let key = slug_key(&text);
    (DEFAULT_CATEGORY.to_string(), key, text)
}

/// Lowercase a tag, strip delimiter characters (`:`, `[`, `]`), and replace whitespace with `-`.
fn normalize_tag(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            ':' | '[' | ']' => '-',
            other => other,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("-")
}

/// Derive a stable key from free-form text (first few alphanumeric words).
fn slug_key(text: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    for word in text.split_whitespace() {
        let cleaned: String = word
            .chars()
            .filter(|c| c.is_alphanumeric())
            .collect::<String>()
            .to_lowercase();
        if cleaned.is_empty() {
            continue;
        }
        words.push(cleaned);
        if words.len() == 4 {
            break;
        }
    }
    if words.is_empty() {
        "entry".to_string()
    } else {
        words.join("-")
    }
}

/// Collapse newlines/tabs in an entry so every entry stays on one line.
fn flatten_text(raw: &str) -> String {
    let one_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = one_line.chars().count();
    if count > MAX_ENTRY_CHARS {
        let mut out: String = one_line.chars().take(MAX_ENTRY_CHARS).collect();
        out.push('…');
        out
    } else {
        one_line
    }
}

/// Durable learning store rooted at `<home_dir>/memory/LEARNING.md`.
#[derive(Debug, Clone)]
pub struct LearningStore {
    home_dir: PathBuf,
}

impl LearningStore {
    /// Create a store rooted at `home_dir` (the file lives at
    /// `<home_dir>/memory/LEARNING.md`).
    pub fn new(home_dir: impl Into<PathBuf>) -> Self {
        Self {
            home_dir: home_dir.into(),
        }
    }

    /// Root directory the store was created with.
    pub fn home_dir(&self) -> &Path {
        &self.home_dir
    }

    /// Directory holding the learning file (`<home_dir>/memory`).
    pub fn dir(&self) -> PathBuf {
        self.home_dir.join(LEARNING_DIR)
    }

    /// Absolute path of `LEARNING.md`.
    pub fn path(&self) -> PathBuf {
        self.dir().join(LEARNING_FILE)
    }

    /// True when the file exists on disk.
    pub fn exists(&self) -> bool {
        self.path().exists()
    }

    /// Read the raw file. A missing file yields an empty string (never an
    /// error); unreadable files surface the OS error.
    pub fn read(&self) -> Result<String> {
        let path = self.path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
            Err(e) => Err(PorcupineError::Io(format!("read {}: {e}", path.display()))),
        }
    }

    /// Read the file if it exists, `None` when it has not been created yet.
    pub fn read_optional(&self) -> Result<Option<String>> {
        let path = self.path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PorcupineError::Io(format!("read {}: {e}", path.display()))),
        }
    }

    /// Parse every entry currently stored (empty when the file is missing).
    pub fn entries(&self) -> Result<Vec<LearningEntry>> {
        let raw = self.read()?;
        Ok(parse_learning_body(&raw).1)
    }

    /// Append one entry, replacing any existing entry with the same
    /// `(category, key)`. Creates the directory and file (with heading and
    /// header note) on first write. The file stays compact: a replacement
    /// rewrites the existing line in place instead of adding a duplicate.
    pub fn append(&self, category: &str, key: &str, text: &str) -> Result<LearningEntry> {
        let text = flatten_text(text);
        if text.is_empty() {
            return Err(PorcupineError::tool_args(
                "learning",
                "`text` is required for append",
            ));
        }
        let category = {
            let c = normalize_tag(category);
            if c.is_empty() {
                DEFAULT_CATEGORY.to_string()
            } else {
                c
            }
        };
        let key = {
            let k = normalize_tag(key);
            if k.is_empty() {
                slug_key(&text)
            } else {
                k
            }
        };

        let raw = self.read()?;
        let (preamble, mut entries) = parse_learning_body(&raw);
        let replacement = LearningEntry {
            index: 0,
            category: category.clone(),
            key: key.clone(),
            text: text.clone(),
        };
        if let Some(existing) = entries
            .iter_mut()
            .find(|e| e.category == category && e.key == key)
        {
            existing.text = text.clone();
            existing.index = 0;
        } else {
            entries.push(replacement);
        }
        let next = rebuild(&preamble, &entries);
        self.write_raw(&next)?;
        Ok(LearningEntry {
            index: entries
                .iter()
                .position(|e| e.category == category && e.key == key)
                .map(|i| i + 1)
                .unwrap_or(entries.len()),
            category,
            key,
            text,
        })
    }

    /// Every entry whose text, key or category matches at least one of the
    /// whitespace-separated `query` terms (case-insensitive).
    ///
    /// An empty/whitespace query returns every entry.
    pub fn search(&self, query: &str) -> Result<Vec<LearningEntry>> {
        let entries = self.entries()?;
        let terms: Vec<String> = query
            .split_whitespace()
            .map(|t| t.to_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        if terms.is_empty() {
            return Ok(entries);
        }
        Ok(entries
            .into_iter()
            .filter(|entry| {
                let haystack = format!(
                    "{} {} {}",
                    entry.category,
                    entry.key,
                    entry.text.to_lowercase()
                );
                terms.iter().any(|t| haystack.contains(t.as_str()))
            })
            .collect())
    }

    /// Remove every entry, keeping the preamble (heading/header note) so the
    /// file stays a valid learning store. A missing file is left missing.
    pub fn clear(&self) -> Result<()> {
        if !self.path().exists() {
            return Ok(());
        }
        let raw = self.read()?;
        let (preamble, _) = parse_learning_body(&raw);
        let next = rebuild(&preamble, &[]);
        self.write_raw(&next)?;
        Ok(())
    }

    /// Remove one entry by `(category, key)`. Returns `true` when a line was
    /// removed.
    pub fn remove(&self, category: &str, key: &str) -> Result<bool> {
        let category = normalize_tag(category);
        let key = normalize_tag(key);
        let raw = self.read()?;
        let (preamble, mut entries) = parse_learning_body(&raw);
        let before = entries.len();
        entries.retain(|e| !(e.category == category && e.key == key));
        if entries.len() == before {
            return Ok(false);
        }
        self.write_raw(&rebuild(&preamble, &entries))?;
        Ok(true)
    }

    /// Write `content` to `LEARNING.md` (atomic temp + rename), creating the
    /// directory when needed.
    pub fn write_raw(&self, content: &str) -> Result<PathBuf> {
        let path = self.path();
        write_atomic(&path, content.as_bytes())?;
        Ok(path)
    }
}

/// Rebuild the file body from a preserved preamble and the entry list.
fn rebuild(preamble: &[String], entries: &[LearningEntry]) -> String {
    let mut out = String::new();
    if preamble.iter().all(|l| l.trim().is_empty()) {
        out.push_str(LEARNING_HEADING);
        out.push('\n');
        out.push_str(LEARNING_HEADER_NOTE);
        out.push_str("\n\n");
    } else {
        out.push_str(preamble.join("\n").trim_end_matches('\n'));
        out.push_str("\n\n");
    }
    for entry in entries {
        out.push_str(&entry.render());
        out.push('\n');
    }
    if entries.is_empty() {
        out.push('\n');
    }
    out
}

/// Atomic write: sibling temp file + rename, creating parent directories.
fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent).map_err(|e| {
            PorcupineError::Io(format!("create parent dir {}: {e}", parent.display()))
        })?;
    }
    let dir = parent.unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| LEARNING_FILE.to_string());
    let tmp = dir.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    if let Err(e) = std::fs::write(&tmp, content) {
        let _ = std::fs::remove_file(&tmp);
        return Err(PorcupineError::Io(format!("write {}: {e}", tmp.display())));
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let copy = std::fs::copy(&tmp, path);
        let _ = std::fs::remove_file(&tmp);
        if let Err(e2) = copy {
            return Err(PorcupineError::Io(format!(
                "rename {} to {}: {e} (copy also failed: {e2})",
                tmp.display(),
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (tempfile::TempDir, LearningStore) {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = LearningStore::new(dir.path());
        (dir, store)
    }

    #[test]
    fn path_is_under_home_memory() {
        let (dir, store) = store();
        assert_eq!(store.path(), dir.path().join("memory").join("LEARNING.md"));
        assert_eq!(store.dir(), dir.path().join("memory"));
    }

    #[test]
    fn missing_file_reads_empty() {
        let (_dir, store) = store();
        assert!(!store.exists());
        assert_eq!(store.read().unwrap(), "");
        assert!(store.entries().unwrap().is_empty());
        assert_eq!(store.read_optional().unwrap(), None);
        // clear() on a missing file is a no-op, not an error.
        store.clear().unwrap();
        assert!(!store.exists());
    }

    #[test]
    fn append_creates_file_and_roundtrips() {
        let (_dir, store) = store();
        let entry = store
            .append(
                "workflow",
                "cargo-test",
                "Run cargo test before every commit.",
            )
            .unwrap();
        assert_eq!(entry.category, "workflow");
        assert_eq!(entry.key, "cargo-test");
        assert_eq!(entry.index, 1);

        assert!(store.exists());
        let raw = store.read().unwrap();
        assert!(raw.starts_with(LEARNING_HEADING), "{raw}");
        assert!(raw.contains("Durable lessons learned"), "{raw}");
        assert!(raw.contains("- [workflow:cargo-test] Run cargo test before every commit."));

        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].category, "workflow");
        assert_eq!(entries[0].key, "cargo-test");
        assert_eq!(entries[0].text, "Run cargo test before every commit.");
        assert_eq!(entries[0].index, 1);
    }

    #[test]
    fn append_twice_with_different_keys_keeps_both() {
        let (_dir, store) = store();
        store
            .append("env", "home", "State lives in ~/.porcupine-rs")
            .unwrap();
        store
            .append("env", "editor", "User prefers vim keybindings")
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "home");
        assert_eq!(entries[1].key, "editor");
        assert_eq!(entries[1].index, 2);
    }

    #[test]
    fn same_key_replaces_in_place() {
        let (_dir, store) = store();
        store
            .append("env", "home", "state lives in ~/.porcupine-rs")
            .unwrap();
        store.append("workflow", "keep", "keep this one").unwrap();
        store
            .append("env", "home", "state lives in $PORCUPINE_RS_HOME")
            .unwrap();

        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 2, "no duplicate line: {entries:?}");
        assert_eq!(entries[0].key, "home");
        assert_eq!(entries[0].text, "state lives in $PORCUPINE_RS_HOME");
        assert_eq!(entries[1].key, "keep");

        // The old fact is gone from the file entirely.
        let raw = store.read().unwrap();
        assert!(!raw.contains("~/.porcupine-rs"), "{raw}");
        assert_eq!(raw.matches("[env:home]").count(), 1, "{raw}");
    }

    #[test]
    fn same_key_in_different_categories_is_distinct() {
        let (_dir, store) = store();
        store.append("env", "home", "one").unwrap();
        store.append("workflow", "home", "two").unwrap();
        assert_eq!(store.entries().unwrap().len(), 2);
    }

    #[test]
    fn append_trims_and_flattens_text() {
        let (_dir, store) = store();
        store
            .append(
                "  WorkFlow  ",
                "  Cargo Test ",
                "  line one\nline two\tline three  ",
            )
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries[0].category, "workflow");
        assert_eq!(entries[0].key, "cargo-test");
        assert_eq!(entries[0].text, "line one line two line three");
        // One physical line per entry.
        assert_eq!(
            store
                .read()
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("- "))
                .count(),
            1
        );
    }

    #[test]
    fn append_rejects_empty_text() {
        let (_dir, store) = store();
        let err = store.append("env", "k", "   ").unwrap_err();
        assert!(err.to_string().contains("text"), "{err}");
        assert!(!store.exists());
    }

    #[test]
    fn append_derives_key_from_text_when_missing() {
        let (_dir, store) = store();
        let entry = store
            .append("", "", "Prefer small focused commits")
            .unwrap();
        assert_eq!(entry.category, DEFAULT_CATEGORY);
        assert_eq!(entry.key, "prefer-small-focused-commits");
        assert_eq!(store.entries().unwrap().len(), 1);
    }

    #[test]
    fn long_text_is_truncated() {
        let (_dir, store) = store();
        let long = "word ".repeat(400);
        let entry = store.append("notes", "long", &long).unwrap();
        assert_eq!(entry.text.chars().count(), MAX_ENTRY_CHARS + 1);
        assert!(entry.text.ends_with('…'));
        assert_eq!(
            store
                .read()
                .unwrap()
                .lines()
                .filter(|l| l.starts_with("- "))
                .count(),
            1
        );
    }

    #[test]
    fn search_matches_case_insensitively() {
        let (_dir, store) = store();
        store
            .append("env", "home", "State lives in ~/.porcupine-rs")
            .unwrap();
        store
            .append("workflow", "test", "Run CARGO TEST before committing")
            .unwrap();
        store
            .append("notes", "windows", "Windows paths need care")
            .unwrap();

        let hits = store.search("cargo test").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].key, "test");

        // Terms are OR-ed and case-insensitive.
        let hits = store.search("PORCUPINE windows").unwrap();
        assert_eq!(hits.len(), 2);

        // Category and key are searchable too.
        assert_eq!(store.search("env").unwrap().len(), 1);

        // Empty query returns everything.
        assert_eq!(store.search("   ").unwrap().len(), 3);
        // No match.
        assert!(store.search("nonexistent-token").unwrap().is_empty());
    }

    #[test]
    fn clear_keeps_preamble_and_removes_entries() {
        let (_dir, store) = store();
        store.append("env", "home", "one").unwrap();
        store.append("env", "editor", "two").unwrap();
        store.clear().unwrap();

        assert!(store.entries().unwrap().is_empty());
        let raw = store.read().unwrap();
        assert!(raw.contains(LEARNING_HEADING), "{raw}");
        assert!(raw.contains("Durable lessons learned"), "{raw}");
        assert!(!raw.contains("[env:"), "{raw}");
        // A cleared store re-parses to zero entries.
        assert!(parse_learning_body(&raw).1.is_empty(), "{raw}");

        // The store still works after a clear.
        store.append("env", "home", "three").unwrap();
        assert_eq!(store.entries().unwrap().len(), 1);
        assert_eq!(store.entries().unwrap()[0].text, "three");
    }

    #[test]
    fn remove_deletes_only_the_matching_entry() {
        let (_dir, store) = store();
        store.append("env", "home", "one").unwrap();
        store.append("env", "editor", "two").unwrap();
        assert!(store.remove("env", "home").unwrap());
        assert!(!store.remove("env", "missing").unwrap());
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "editor");
    }

    #[test]
    fn preamble_written_by_a_user_is_preserved() {
        let (_dir, store) = store();
        let custom = "# My learnings\n\n<!-- user notes below -->\n\n";
        store.write_raw(custom).unwrap();
        store.append("env", "home", "state dir").unwrap();
        let raw = store.read().unwrap();
        assert!(raw.starts_with("# My learnings"), "{raw}");
        assert!(raw.contains("<!-- user notes below -->"), "{raw}");
        assert!(raw.contains("- [env:home] state dir"), "{raw}");
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1, "{raw}");
        assert_eq!(entries[0].category, "env");
    }

    #[test]
    fn lenient_parsing_accepts_unprefixed_bullets() {
        let (_dir, store) = store();
        store
            .write_raw("# LEARNING\n\n- a plain bullet with no tag\n- [env:home] tagged\nplain text line\n")
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].category, DEFAULT_CATEGORY);
        assert_eq!(entries[0].key, "a-plain-bullet-with");
        assert_eq!(entries[0].text, "a plain bullet with no tag");
        assert_eq!(entries[1].category, "env");
        assert_eq!(entries[1].key, "home");
        assert_eq!(entries[2].category, DEFAULT_CATEGORY);
        assert_eq!(entries[2].text, "plain text line");
    }

    #[test]
    fn replaces_an_unprefixed_entry_by_derived_key() {
        let (_dir, store) = store();
        store
            .write_raw("# LEARNING\n\n- prefer small commits\n")
            .unwrap();
        store
            .append(
                DEFAULT_CATEGORY,
                "prefer-small-commits",
                "prefer small atomic commits",
            )
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].text, "prefer small atomic commits");
    }

    #[test]
    fn crlf_input_is_normalized() {
        let (_dir, store) = store();
        store
            .write_raw("# LEARNING\r\n\r\n- [env:home] one\r\n")
            .unwrap();
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "one");
    }

    #[test]
    fn render_roundtrips_through_parse() {
        let entry = LearningEntry {
            index: 1,
            category: "env".to_string(),
            key: "home".to_string(),
            text: "state dir".to_string(),
        };
        let (_, parsed) = parse_learning_body(&entry.render());
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].category, "env");
        assert_eq!(parsed[0].key, "home");
        assert_eq!(parsed[0].text, "state dir");
    }
}
