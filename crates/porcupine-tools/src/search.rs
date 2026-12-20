//! Search tools: `grep` (regex content search) and `find` (glob path search).
//! Both use the `ignore` crate walker and therefore respect `.gitignore`,
//! `.ignore`, hidden-file rules and skip binary files.

use crate::util::{object_schema, opt_bool, opt_nonempty, opt_u64, req_str};
use async_trait::async_trait;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use std::path::{Path, PathBuf};

/// Maximum bytes per file we are willing to read during grep.
const GREP_MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Maximum characters of matched line text echoed in the output.
const GREP_MAX_LINE_CHARS: usize = 400;

#[derive(Debug, Default, Clone)]
pub struct GrepTool;

impl GrepTool {
    pub fn new() -> Self {
        Self
    }
}

fn build_regex(pattern: &str, fixed_strings: bool, case_sensitive: bool) -> Result<regex::Regex> {
    let source: std::borrow::Cow<'_, str> = if fixed_strings {
        std::borrow::Cow::Owned(regex::escape(pattern))
    } else {
        std::borrow::Cow::Borrowed(pattern)
    };
    regex::RegexBuilder::new(&source)
        .case_insensitive(!case_sensitive)
        .multi_line(false)
        .build()
        .map_err(|e| PorcupineError::tool_args("grep", format!("invalid regex `{pattern}`: {e}")))
}

#[async_trait]
impl ToolTrait for GrepTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "grep".to_string(),
            description: "Search file contents with a regular expression using the ripgrep-style \
                          `ignore` walker (respects .gitignore, skips hidden and binary files). \
                          Output lines are `path:line: text`."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "pattern": { "type": "string", "description": "Regular expression (or literal text when fixed_strings=true)" },
                    "path": { "type": "string", "description": "File or directory to search (default \".\")" },
                    "glob": { "type": "string", "description": "Glob filter for candidate files, e.g. `**/*.rs` or `*.toml`" },
                    "case_sensitive": { "type": "boolean", "description": "Case-sensitive matching (default true)" },
                    "max_results": { "type": "integer", "minimum": 1, "description": "Maximum matching lines to return (default 100)" },
                    "fixed_strings": { "type": "boolean", "description": "Treat the pattern as a literal string (default false)" }
                }),
                &["pattern"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "search".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = req_str(&args, "grep", "pattern")?;
        if pattern.is_empty() {
            return Ok(ToolOutput::error("grep: pattern must not be empty"));
        }
        let case_sensitive = opt_bool(&args, "case_sensitive", true);
        let fixed_strings = opt_bool(&args, "fixed_strings", false);
        let max_results = opt_u64(&args, "max_results", 100).max(1) as usize;
        let regex = match build_regex(&pattern, fixed_strings, case_sensitive) {
            Ok(r) => r,
            Err(e) => return Ok(ToolOutput::error(e.to_string())),
        };
        let root = crate::util::resolve(
            ctx,
            &opt_nonempty(&args, "path").unwrap_or_else(|| ".".to_string()),
        );
        if !root.exists() {
            return Ok(ToolOutput::error(format!(
                "grep: path not found: {}",
                root.display()
            )));
        }
        let glob_set = match opt_nonempty(&args, "glob") {
            Some(g) => match build_glob_set(std::slice::from_ref(&g)) {
                Ok(set) => Some(set),
                Err(e) => return Ok(ToolOutput::error(format!("grep: invalid glob `{g}`: {e}"))),
            },
            None => None,
        };

        let root_display = root.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            grep_blocking(&root_display, &regex, glob_set.as_ref(), max_results)
        })
        .await
        .map_err(|e| PorcupineError::tool("grep", format!("search task failed: {e}")))?;

        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => return Ok(ToolOutput::error(format!("grep: {e}"))),
        };
        let mut out = String::new();
        let mut files: Vec<String> = Vec::new();
        for m in &outcome.matches {
            let display = crate::util::display_path(ctx, &m.file);
            if !files.contains(&display) {
                files.push(display.clone());
            }
            let text = crate::util::truncate_chars(m.text.trim_end(), GREP_MAX_LINE_CHARS);
            out.push_str(&format!("{display}:{}: {text}\n", m.line));
        }
        if outcome.truncated {
            out.push_str(&format!(
                "… results truncated at {max_results} matches; narrow the pattern, add a glob, or raise max_results\n"
            ));
        }
        if outcome.matches.is_empty() {
            out = format!(
                "no matches for `{pattern}` in {}",
                crate::util::display_path(ctx, &root)
            );
        }
        Ok(ToolOutput::ok(out).with_metadata(serde_json::json!({
            "matches": outcome.matches.len(),
            "files": files.len(),
            "files_list": files,
            "truncated": outcome.truncated,
        })))
    }
}

struct GrepHit {
    file: PathBuf,
    line: usize,
    text: String,
}

struct GrepOutcome {
    matches: Vec<GrepHit>,
    truncated: bool,
}

fn grep_blocking(
    root: &Path,
    regex: &regex::Regex,
    glob_set: Option<&GlobSet>,
    max_results: usize,
) -> std::result::Result<GrepOutcome, String> {
    let mut matches = Vec::new();
    let mut truncated = false;

    let mut visit_file = |path: &Path| -> bool {
        if let Some(gs) = glob_set {
            let rel = path.strip_prefix(root).unwrap_or(path);
            if !gs.is_match(rel) && !gs.is_match(path) {
                return true;
            }
        }
        let meta = match std::fs::metadata(path) {
            Ok(m) => m,
            Err(_) => return true,
        };
        if meta.len() == 0 || meta.len() > GREP_MAX_FILE_BYTES {
            return true;
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(_) => return true,
        };
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return true;
        }
        let text = String::from_utf8_lossy(&bytes);
        for (idx, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if regex.is_match(line) {
                if matches.len() >= max_results {
                    truncated = true;
                    return false;
                }
                matches.push(GrepHit {
                    file: path.to_path_buf(),
                    line: idx + 1,
                    text: line.to_string(),
                });
            }
        }
        true
    };

    if root.is_file() {
        let _ = visit_file(root);
        return Ok(GrepOutcome { matches, truncated });
    }

    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .parents(true)
        .follow_links(false);
    for entry in builder.build().flatten() {
        if entry.file_type().map(|ft| ft.is_file()).unwrap_or(false) && !visit_file(entry.path()) {
            break;
        }
    }
    matches.sort_by(|a, b| a.file.cmp(&b.file).then(a.line.cmp(&b.line)));
    Ok(GrepOutcome { matches, truncated })
}

fn build_glob_set(patterns: &[String]) -> std::result::Result<GlobSet, String> {
    let mut builder = GlobSetBuilder::new();
    for p in patterns {
        let glob = GlobBuilder::new(p)
            .literal_separator(false)
            .build()
            .map_err(|e| e.to_string())?;
        builder.add(glob);
    }
    builder.build().map_err(|e| e.to_string())
}

#[derive(Debug, Default, Clone)]
pub struct FindTool;

impl FindTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for FindTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "find".to_string(),
            description: "Find files and directories whose path matches a glob pattern, using the \
                          `ignore` walker (respects .gitignore, skips hidden entries). Results are \
                          sorted lexicographically."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "pattern": { "type": "string", "description": "Glob matched against the path relative to the search root, e.g. `**/*.rs` or `src/*.toml`" },
                    "path": { "type": "string", "description": "Directory to search (default \".\")" },
                    "max_results": { "type": "integer", "minimum": 1, "description": "Maximum paths to return (default 500)" }
                }),
                &["pattern"],
            ),
            risk: ToolRisk::ReadOnly,
            category: "search".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let pattern = req_str(&args, "find", "pattern")?;
        if pattern.is_empty() {
            return Ok(ToolOutput::error("find: pattern must not be empty"));
        }
        let max_results = opt_u64(&args, "max_results", 500).max(1) as usize;
        let root = crate::util::resolve(
            ctx,
            &opt_nonempty(&args, "path").unwrap_or_else(|| ".".to_string()),
        );
        if !root.exists() {
            return Ok(ToolOutput::error(format!(
                "find: path not found: {}",
                root.display()
            )));
        }
        let glob_set = match build_glob_set(std::slice::from_ref(&pattern)) {
            Ok(s) => s,
            Err(e) => {
                return Ok(ToolOutput::error(format!(
                    "find: invalid glob `{pattern}`: {e}"
                )))
            }
        };

        let root_display = root.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            find_blocking(&root_display, &glob_set, max_results)
        })
        .await
        .map_err(|e| PorcupineError::tool("find", format!("search task failed: {e}")))?;

        let outcome = match outcome {
            Ok(o) => o,
            Err(e) => return Ok(ToolOutput::error(format!("find: {e}"))),
        };
        if outcome.paths.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "no paths matching `{pattern}` under {}",
                crate::util::display_path(ctx, &root)
            ))
            .with_metadata(serde_json::json!({
                "count": 0,
                "truncated": false,
            })));
        }
        let mut out = String::new();
        for p in &outcome.paths {
            out.push_str(&crate::util::display_path(ctx, p));
            out.push('\n');
        }
        if outcome.truncated {
            out.push_str(&format!(
                "… results truncated at {max_results} paths; narrow the pattern or raise max_results\n"
            ));
        }
        Ok(ToolOutput::ok(out).with_metadata(serde_json::json!({
            "count": outcome.paths.len(),
            "truncated": outcome.truncated,
        })))
    }
}

struct FindOutcome {
    paths: Vec<PathBuf>,
    truncated: bool,
}

fn find_blocking(
    root: &Path,
    glob_set: &GlobSet,
    max_results: usize,
) -> std::result::Result<FindOutcome, String> {
    let mut paths = Vec::new();
    let mut truncated = false;
    if root.is_file() {
        if glob_set.is_match(root) {
            paths.push(root.to_path_buf());
        }
        return Ok(FindOutcome { paths, truncated });
    }
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .require_git(false)
        .parents(true)
        .follow_links(false);
    for entry in builder.build().flatten() {
        let path = entry.path();
        if path == root {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        if glob_set.is_match(rel) || glob_set.is_match(path) {
            paths.push(path.to_path_buf());
            if paths.len() >= max_results {
                truncated = true;
                break;
            }
        }
    }
    paths.sort();
    Ok(FindOutcome { paths, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn setup(dir: &Path) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("ignored")).unwrap();
        std::fs::write(dir.join(".gitignore"), "ignored/\n*.log\n").unwrap();
        std::fs::write(
            dir.join("src/main.rs"),
            "fn main() {\n    println!(\"Needle\");\n}\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("src/lib.rs"),
            "// needle in lib\npub fn needle() {}\n",
        )
        .unwrap();
        std::fs::write(dir.join("ignored/x.rs"), "needle ignored\n").unwrap();
        std::fs::write(dir.join("debug.log"), "needle log\n").unwrap();
        std::fs::write(
            dir.join("bin.dat"),
            [0u8, b'n', b'e', b'e', b'd', b'l', b'e', 0],
        )
        .unwrap();
    }

    #[tokio::test]
    async fn grep_respects_gitignore_binary_and_reports_metadata() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let ctx = test_cwd(tmp.path());
        let out = GrepTool::new()
            .execute(
                serde_json::json!({"pattern": "needle", "case_sensitive": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.clone().unwrap();
        // Two case-sensitive matches: both lines of src/lib.rs. src/main.rs
        // has "Needle" (capitalised) and is excluded by case sensitivity;
        // ignored/, debug.log and bin.dat are excluded by the walker.
        assert_eq!(meta["matches"], 2);
        assert_eq!(meta["files"], 1);
        assert_eq!(meta["truncated"], false);
        assert!(out.content.contains("src/lib.rs:1: // needle in lib"));
        assert!(out.content.contains("src/lib.rs:2: pub fn needle() {}"));
        assert!(!out.content.contains("src/main.rs"));
        assert!(!out.content.contains("ignored/"));
        assert!(!out.content.contains("debug.log"));
    }

    #[tokio::test]
    async fn grep_case_insensitive_and_glob_filter() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let ctx = test_cwd(tmp.path());
        let out = GrepTool::new()
            .execute(
                serde_json::json!({"pattern": "Needle", "case_sensitive": false, "glob": "**/*.rs"}),
                &ctx,
            )
            .await
            .unwrap();
        let meta = out.metadata.clone().unwrap();
        assert_eq!(meta["matches"], 3);
        assert_eq!(meta["files"], 2);
    }

    #[tokio::test]
    async fn grep_truncation_and_fixed_strings_and_invalid_regex() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "x\nx\nx\nx\nx\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let out = GrepTool::new()
            .execute(serde_json::json!({"pattern": "x", "max_results": 2}), &ctx)
            .await
            .unwrap();
        assert_eq!(out.metadata.clone().unwrap()["matches"], 2);
        assert_eq!(out.metadata.unwrap()["truncated"], true);
        assert!(out.content.contains("truncated"));

        let fixed = GrepTool::new()
            .execute(
                serde_json::json!({"pattern": "x (", "fixed_strings": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!fixed.is_error);
        assert_eq!(fixed.metadata.unwrap()["matches"], 0);

        let bad = GrepTool::new()
            .execute(serde_json::json!({"pattern": "("}), &ctx)
            .await
            .unwrap();
        assert!(bad.is_error);
        assert!(bad.content.contains("invalid regex"));
    }

    #[tokio::test]
    async fn find_matches_globs_and_is_sorted() {
        let tmp = tempfile::tempdir().unwrap();
        setup(tmp.path());
        let ctx = test_cwd(tmp.path());
        let out = FindTool::new()
            .execute(serde_json::json!({"pattern": "**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let lines: Vec<&str> = out.content.lines().collect();
        assert_eq!(lines, vec!["src/lib.rs", "src/main.rs"]);
        assert_eq!(out.metadata.unwrap()["count"], 2);
    }

    #[tokio::test]
    async fn find_handles_no_matches_and_bad_glob() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("a.txt"), "hi").unwrap();
        let ctx = test_cwd(tmp.path());
        let none = FindTool::new()
            .execute(serde_json::json!({"pattern": "*.zzz"}), &ctx)
            .await
            .unwrap();
        assert!(!none.is_error);
        assert!(none.content.contains("no paths matching"));
        assert_eq!(none.metadata.unwrap()["count"], 0);

        let bad = FindTool::new()
            .execute(
                serde_json::json!({"pattern": "[", "path": "missing-dir"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(bad.is_error);
    }

    #[tokio::test]
    async fn grep_on_single_file_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("only.txt"), "alpha\nbeta\n").unwrap();
        let ctx = test_cwd(tmp.path());
        let out = GrepTool::new()
            .execute(
                serde_json::json!({"pattern": "beta", "path": "only.txt"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.content.contains("only.txt:2: beta"));
    }
}
