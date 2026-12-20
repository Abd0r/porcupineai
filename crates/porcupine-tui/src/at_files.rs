//! Workspace `@file` fuzzy index.
//!
//! Three small building blocks for the composer's `@` completion:
//!
//! * [`scan_workspace_files`] / [`WorkspaceFiles`] — a bounded, ignore-aware
//!   walk of the workspace (`ignore::WalkBuilder`, so `.gitignore`,
//!   `.ignore` and `.git/info/exclude` are honoured) capped at
//!   [`MAX_WORKSPACE_FILES`] entries and sorted deterministically.
//! * [`extract_at_query`] — find the active `@token` under the caret.
//! * [`match_files`] — rank the snapshot against the token with
//!   [`crate::fuzzy::fuzzy_filter`].
//!
//! All behaviour is exercised by the unit tests at the bottom of this module.

use std::path::Path;

use ignore::WalkBuilder;

use crate::fuzzy::fuzzy_filter;

/// Upper bound on the number of files a workspace scan will collect. The walk
/// stops as soon as the cap is reached, so even enormous repositories stay
/// instant.
pub const MAX_WORKSPACE_FILES: usize = 5_000;

/// Directory names that are never worth indexing, even when they are not
/// covered by an ignore file (a fresh clone often has no `target/` rule).
const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

/// A reusable snapshot of the workspace's files.
///
/// The host scans once (e.g. when the workspace changes) and then calls
/// [`WorkspaceFiles::matches`] on every keystroke.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceFiles {
    files: Vec<String>,
    truncated: bool,
    scanned: bool,
}

impl WorkspaceFiles {
    /// An empty snapshot that has not been scanned yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// Scan `root` once and remember the result.
    pub fn scan(root: &Path) -> Self {
        let (files, truncated) = scan_with_cap(root, MAX_WORKSPACE_FILES);
        Self {
            files,
            truncated,
            scanned: true,
        }
    }

    /// `true` once a scan has run (even if it found nothing).
    pub fn is_scanned(&self) -> bool {
        self.scanned
    }

    /// `true` when the walk hit [`MAX_WORKSPACE_FILES`] and stopped early.
    pub fn truncated(&self) -> bool {
        self.truncated
    }

    /// Every indexed path, workspace-relative with `/` separators, sorted.
    pub fn files(&self) -> &[String] {
        &self.files
    }

    /// Number of indexed files.
    pub fn len(&self) -> usize {
        self.files.len()
    }

    /// `true` when the snapshot holds no files.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Rank the snapshot against `query`, best first, at most `limit` results.
    ///
    /// An empty query lists the first `limit` files in their deterministic
    /// (sorted) order.
    pub fn matches(&self, query: &str, limit: usize) -> Vec<String> {
        match_files(&self.files, query, limit)
    }
}

/// Walk `root` and return up to [`MAX_WORKSPACE_FILES`] workspace-relative
/// paths, forward-slash normalized and sorted lexicographically.
///
/// `.gitignore` / `.ignore` / `.git/info/exclude` are honoured, hidden files
/// are skipped, and `.git`, `target` and `node_modules` directories are never
/// descended into. A missing or non-directory `root` yields an empty vector.
pub fn scan_workspace_files(root: &Path) -> Vec<String> {
    scan_with_cap(root, MAX_WORKSPACE_FILES).0
}

/// Like [`scan_workspace_files`] but reports whether the cap cut the walk
/// short.
fn scan_with_cap(root: &Path, cap: usize) -> (Vec<String>, bool) {
    if cap == 0 || !root.is_dir() {
        return (Vec::new(), false);
    }
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true) // skip dotfiles by default
        .follow_links(false)
        // Honour `.gitignore` even outside a real git checkout (the `ignore`
        // default requires a `.git` directory before `.gitignore` applies).
        .require_git(false)
        .sort_by_file_path(|a, b| a.cmp(b));
    builder.filter_entry(|entry| match entry.file_name().to_str() {
        Some(name) => !SKIPPED_DIRS.contains(&name),
        None => true,
    });

    let mut files: Vec<String> = Vec::new();
    let mut truncated = false;

    // The sequential walker keeps this free of background threads, yields
    // entries in sorted order, and skips unreadable entries (`Err`) instead of
    // aborting the scan.
    for result in builder.build() {
        if truncated {
            break;
        }
        // Unreadable entries come through as `Err` and are skipped; only plain
        // files are indexed.
        let Ok(entry) = result else {
            continue;
        };
        if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
            continue;
        }
        let Some(rel) = entry.path().strip_prefix(root).ok() else {
            continue;
        };
        let normalized = normalize_rel_path(rel);
        if normalized.is_empty() {
            continue;
        }
        if files.len() >= cap {
            truncated = true;
            break;
        }
        files.push(normalized);
    }

    // The entry filter already prunes these directories; this is a belt-and-
    // braces guard in case a rule ever lets an entry slip through.
    files.retain(|f| {
        !f.split('/')
            .any(|segment| SKIPPED_DIRS.contains(&segment) && segment != f)
    });
    files.sort();
    files.dedup();
    (files, truncated)
}

/// Join a workspace-relative path with `/` separators.
fn normalize_rel_path(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

/// Locate the active `@token` under `cursor` (a byte index into `input`).
///
/// Returns `(start, end, query)` where `start` is the byte index of the `@`,
/// `end` is the byte index just past the token, and `query` is the token text
/// *without* the leading `@`.
///
/// The `@` must be at the start of the input or preceded by whitespace, so an
/// e-mail like `a@b.com` is not treated as a mention. The token runs until the
/// next whitespace character; `cursor` may sit anywhere inside it (or right
/// after the `@`), and the returned range always covers the whole token.
///
/// An empty query (a lone `@`) is valid — hosts use it to list every file.
///
/// ```
/// use porcupine_tui::at_files::extract_at_query;
/// assert_eq!(
///     extract_at_query("check @src/ma", 13),
///     Some((6, 13, "src/ma".to_string()))
/// );
/// assert_eq!(extract_at_query("a@b.com", 3), None);
/// ```
pub fn extract_at_query(input: &str, cursor: usize) -> Option<(usize, usize, String)> {
    if input.is_empty() {
        return None;
    }
    // Clamp to a char boundary so slicing below can never panic.
    let mut cursor = cursor.min(input.len());
    while cursor > 0 && !input.is_char_boundary(cursor) {
        cursor -= 1;
    }

    // Walk back to the start of the whitespace-delimited token containing the
    // caret. A caret sitting right after whitespace has no token under it.
    let mut start = cursor;
    while start > 0 {
        let prev = input[..start].chars().next_back()?;
        if prev.is_whitespace() {
            break;
        }
        start -= prev.len_utf8();
    }

    let token_end = input[start..]
        .find(char::is_whitespace)
        .map(|i| start + i)
        .unwrap_or(input.len());

    if !input[start..].starts_with('@') {
        return None;
    }
    Some((start, token_end, input[start + 1..token_end].to_string()))
}

/// Rank `files` against `query` with [`crate::fuzzy::fuzzy_filter`], best
/// first, at most `limit` results.
///
/// An empty (or whitespace-only) query returns the first `limit` files in
/// their existing order, so the caller's sorted snapshot is preserved.
pub fn match_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    if limit == 0 || files.is_empty() {
        return Vec::new();
    }
    let query = query.trim();
    if query.is_empty() {
        return files.iter().take(limit).cloned().collect();
    }
    fuzzy_filter(files, query, |f| f.clone())
        .into_iter()
        .take(limit)
        .filter_map(|idx| files.get(idx).cloned())
        .collect()
}

/// Convenience wrapper: scan `files`, keep only the ones matching `query`.
///
/// Mostly useful for hosts that do not want to hold a [`WorkspaceFiles`].
pub fn match_workspace_files(files: &[String], query: &str, limit: usize) -> Vec<String> {
    match_files(files, query, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// A unique temp directory that removes itself on drop.
    struct TempWorkspace {
        path: PathBuf,
    }

    impl TempWorkspace {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "porcupine-at-files-{tag}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp workspace");
            Self { path }
        }

        fn write(&self, rel: &str, contents: &str) {
            let full = self.path.join(rel);
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(full, contents).expect("write file");
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempWorkspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    // -----------------------------------------------------------------------
    // extract_at_query
    // -----------------------------------------------------------------------

    #[test]
    fn extracts_at_query_at_end_of_input() {
        let input = "check @src/ma";
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((6, 13, "src/ma".to_string()))
        );
    }

    #[test]
    fn extracts_at_query_at_start_of_input() {
        let input = "@Cargo.toml";
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((0, 11, "Cargo.toml".to_string()))
        );
    }

    #[test]
    fn extracts_at_query_in_the_middle_of_a_line() {
        let input = "look @src/main.rs please";
        let cursor = input.find("main.rs").expect("token") + "main.rs".len();
        assert_eq!(
            extract_at_query(input, cursor),
            Some((5, 17, "src/main.rs".to_string()))
        );
    }

    #[test]
    fn cursor_mid_token_returns_the_whole_token() {
        let input = "check @src/main.rs now";
        // Caret right after `@s`.
        let cursor = input.find('@').expect("at") + 2;
        assert_eq!(
            extract_at_query(input, cursor),
            Some((6, 18, "src/main.rs".to_string()))
        );
        // Caret in the middle of the token.
        let cursor = input.find("main").expect("main");
        assert_eq!(
            extract_at_query(input, cursor),
            Some((6, 18, "src/main.rs".to_string()))
        );
        // Caret at the very end of the token.
        let cursor = input.find("rs").expect("rs") + 2;
        assert_eq!(
            extract_at_query(input, cursor),
            Some((6, 18, "src/main.rs".to_string()))
        );
    }

    #[test]
    fn caret_after_whitespace_has_no_query() {
        let input = "@src ";
        assert_eq!(extract_at_query(input, input.len()), None);
        assert_eq!(extract_at_query("plain text mode", 5), None);
        assert_eq!(extract_at_query("hello", 0), None);
    }

    #[test]
    fn empty_query_after_at_is_accepted() {
        let input = "@";
        assert_eq!(extract_at_query(input, 1), Some((0, 1, String::new())));
        let input = "open @";
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((5, 6, String::new()))
        );
        // Caret directly after the `@`.
        let input = "@readme";
        assert_eq!(
            extract_at_query(input, 1),
            Some((0, 7, "readme".to_string()))
        );
    }

    #[test]
    fn email_like_tokens_are_not_mentions() {
        let input = "mail a@b.com";
        assert_eq!(extract_at_query(input, input.len()), None);
        assert_eq!(extract_at_query("a@b", 3), None);
        // But a `@` after whitespace in the same input still works.
        let input = "a@b.com @src";
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((8, 12, "src".to_string()))
        );
    }

    #[test]
    fn multiline_input_only_matches_the_token_on_the_caret_line() {
        let input = "first line\n@src/ma\nlast @docs";
        let cursor = input.find("src/ma").expect("src") + 6;
        assert_eq!(
            extract_at_query(input, cursor),
            Some((11, 18, "src/ma".to_string()))
        );
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((24, 29, "docs".to_string()))
        );
        // Caret on the newline itself: no token under it.
        let cursor = input.find('\n').expect("newline");
        assert_eq!(extract_at_query(input, cursor), None);
    }

    #[test]
    fn out_of_range_and_non_boundary_cursors_are_clamped() {
        let input = "check @src/ma";
        assert_eq!(
            extract_at_query(input, 9_999),
            Some((6, 13, "src/ma".to_string()))
        );
        // Multi-byte characters must not panic when clamping.
        let input = "héllo @r";
        let mid = input.find('é').expect("é") + 1;
        let _ = extract_at_query(input, mid);
        assert_eq!(
            extract_at_query(input, input.len()),
            Some((7, 9, "r".to_string()))
        );
    }

    // -----------------------------------------------------------------------
    // match_files
    // -----------------------------------------------------------------------

    fn sample_files() -> Vec<String> {
        vec![
            "Cargo.toml".to_string(),
            "docs/guide.md".to_string(),
            "src/main.rs".to_string(),
            "src/model.rs".to_string(),
            "src/picker.rs".to_string(),
            "src/app.rs".to_string(),
        ]
    }

    #[test]
    fn fuzzy_ranking_picks_the_expected_best_match() {
        let files = sample_files();
        let out = match_files(&files, "picker", 6);
        assert_eq!(out, vec!["src/picker.rs".to_string()]);
        let out = match_files(&files, "main", 6);
        assert_eq!(out.first().map(String::as_str), Some("src/main.rs"));
        // `md` matches the markdown extension; `src/model.rs` still matches
        // as an `m`+`d` subsequence, but the extension hit ranks first.
        let out = match_files(&files, "md", 6);
        assert_eq!(out.first().map(String::as_str), Some("docs/guide.md"));
        assert_eq!(out.len(), 2, "unexpected extras: {out:?}");
        // A query with no match yields nothing.
        assert!(match_files(&files, "zzzzzz", 6).is_empty());
    }

    #[test]
    fn limit_is_respected() {
        let files = sample_files();
        assert_eq!(match_files(&files, "src", 2).len(), 2);
        assert_eq!(match_files(&files, "rs", 1).len(), 1);
        assert!(match_files(&files, "src", 0).is_empty());
        assert_eq!(match_files(&files, "", 3).len(), 3);
    }

    #[test]
    fn empty_query_lists_files_in_snapshot_order() {
        let files = sample_files();
        let out = match_files(&files, "", 6);
        assert_eq!(out, files);
        let out = match_files(&files, "   ", 6);
        assert_eq!(out, files);
        let out = match_files(&files, "", 2);
        assert_eq!(out, files[..2].to_vec());
    }

    #[test]
    fn matching_is_deterministic() {
        let files = sample_files();
        let first = match_files(&files, "s", 6);
        for _ in 0..5 {
            assert_eq!(match_files(&files, "s", 6), first);
        }
    }

    // -----------------------------------------------------------------------
    // scan_workspace_files
    // -----------------------------------------------------------------------

    #[test]
    fn scan_respects_gitignore_and_skips_build_directories() {
        let ws = TempWorkspace::new("walk");
        ws.write(".gitignore", "ignored.txt\nignored_dir/\n*.log\n");
        ws.write("ignored.txt", "nope");
        ws.write("ignored_dir/secret.rs", "nope");
        ws.write("debug.log", "nope");
        ws.write("target/debug/build.rs", "nope");
        ws.write("node_modules/left-pad/index.js", "nope");
        ws.write(".hidden/secret.rs", "nope");
        ws.write("keep.txt", "yes");
        ws.write("src/main.rs", "yes");
        ws.write("src/nested/mod.rs", "yes");

        let files = scan_workspace_files(ws.path());
        assert_eq!(
            files,
            vec![
                "keep.txt".to_string(),
                "src/main.rs".to_string(),
                "src/nested/mod.rs".to_string(),
            ],
            "unexpected scan result"
        );
        // Deterministic across runs and forward-slash normalized.
        assert_eq!(files, scan_workspace_files(ws.path()));
        for f in &files {
            assert!(!f.contains('\\'), "path not normalized: {f}");
            assert!(!f.starts_with('/'), "path not relative: {f}");
        }
    }

    #[test]
    fn scan_skips_git_directory_and_orders_paths() {
        let ws = TempWorkspace::new("git");
        ws.write(".git/config", "[core]");
        ws.write(".git/objects/ab/cdef", "nope");
        ws.write("b.txt", "b");
        ws.write("a.txt", "a");
        ws.write("dir/c.txt", "c");

        let files = scan_workspace_files(ws.path());
        assert_eq!(
            files,
            vec![
                "a.txt".to_string(),
                "b.txt".to_string(),
                "dir/c.txt".to_string()
            ]
        );
    }

    #[test]
    fn scan_of_missing_root_is_empty() {
        let missing = std::env::temp_dir().join("porcupine-at-files-does-not-exist-xyz");
        assert!(scan_workspace_files(&missing).is_empty());
        let ws = TempWorkspace::new("empty");
        assert!(scan_workspace_files(ws.path()).is_empty());
    }

    #[test]
    fn scan_cap_stops_the_walk_early() {
        let ws = TempWorkspace::new("cap");
        for i in 0..12 {
            ws.write(&format!("src/file{i:02}.rs"), "x");
        }
        let (files, truncated) = scan_with_cap(ws.path(), 5);
        assert_eq!(files.len(), 5);
        assert!(truncated);
        // Without a cap the full set comes back.
        let (files, truncated) = scan_with_cap(ws.path(), MAX_WORKSPACE_FILES);
        assert_eq!(files.len(), 12);
        assert!(!truncated);
    }

    #[test]
    fn workspace_files_snapshot_ranks_and_reports_state() {
        let ws = TempWorkspace::new("snapshot");
        ws.write("src/main.rs", "x");
        ws.write("src/model.rs", "x");

        let snapshot = WorkspaceFiles::scan(ws.path());
        assert!(snapshot.is_scanned());
        assert!(!snapshot.truncated());
        assert_eq!(snapshot.len(), 2);
        assert!(!snapshot.is_empty());
        assert_eq!(
            snapshot.files(),
            &["src/main.rs".to_string(), "src/model.rs".to_string()]
        );
        assert_eq!(
            snapshot.matches("model", 10),
            vec!["src/model.rs".to_string()]
        );
        assert_eq!(snapshot.matches("", 1), vec!["src/main.rs".to_string()]);
        // `match_workspace_files` mirrors `match_files`.
        assert_eq!(
            match_workspace_files(snapshot.files(), "main", 10),
            vec!["src/main.rs".to_string()]
        );
        // The default snapshot is inert.
        let empty = WorkspaceFiles::new();
        assert!(!empty.is_scanned());
        assert!(empty.is_empty());
    }
}
