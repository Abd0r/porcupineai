//! Fast, zero-dependency Instant Repo Map: extracts key symbols (`fn`, `struct`,
//! `enum`, `trait`, `class`, `interface`, `def`, `func`, etc.) across a repository
//! while respecting `.gitignore`, ranked by entry-point priority and symbol density,
//! and bounded to a strict character/token budget so it never bloats the prompt.

use crate::util::{object_schema, opt_nonempty, opt_u64, resolve};
use async_trait::async_trait;
use ignore::WalkBuilder;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use serde_json::json;
use std::path::{Path, PathBuf};

/// Default character budget for the frozen session repo map (~900 tokens).
pub const DEFAULT_REPO_MAP_CHARS: usize = 3_600;
/// Hard cap on files scanned so huge directories stay sub-50ms.
const MAX_FILES_SCANNED: usize = 1_500;
/// Skip individual source files larger than 256 KiB (generated/minified bundles).
const MAX_FILE_BYTES: u64 = 256 * 1024;
/// Maximum symbols kept per file in the map.
const MAX_SYMBOLS_PER_FILE: usize = 12;

#[derive(Debug, Clone)]
struct FileEntry {
    rel_path: String,
    symbols: Vec<String>,
    score: usize,
}

/// Build a compact, deterministic symbol map of `root` bounded to `max_chars`.
/// Returns an empty string when no source files are found.
///
/// Results are memoized for 8 seconds per `(root, max_chars)` so back-to-back
/// startup resource loads never walk the repository twice.
pub fn build_repo_map(root: &Path, max_chars: usize) -> String {
    if !root.is_dir() || max_chars < 120 {
        return String::new();
    }
    type CacheSlot = Option<(PathBuf, usize, std::time::Instant, String)>;
    static CACHE: std::sync::OnceLock<std::sync::Mutex<CacheSlot>> = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| std::sync::Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((ref c_root, c_max, ts, ref map)) = *guard {
            if c_root == root
                && c_max == max_chars
                && ts.elapsed() < std::time::Duration::from_secs(8)
            {
                return map.clone();
            }
        }
    }
    let out = build_repo_map_uncached(root, max_chars);
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((root.to_path_buf(), max_chars, std::time::Instant::now(), out.clone()));
    }
    out
}

fn build_repo_map_uncached(root: &Path, max_chars: usize) -> String {

    let mut entries: Vec<FileEntry> = Vec::new();
    let mut scanned = 0usize;

    let walker = WalkBuilder::new(root)
        .hidden(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .max_depth(Some(8))
        .build();

    for dent in walker.flatten() {
        if scanned >= MAX_FILES_SCANNED {
            break;
        }
        let path = dent.path();
        if !path.is_file() {
            continue;
        }
        let Some(lang) = detect_lang(path) else {
            continue;
        };
        let Ok(meta) = dent.metadata() else {
            continue;
        };
        if meta.len() == 0 || meta.len() > MAX_FILE_BYTES {
            continue;
        }
        scanned += 1;

        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if should_skip_rel(&rel_str) {
            continue;
        }

        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let symbols = extract_symbols(&content, lang);
        if symbols.is_empty() {
            continue;
        }
        let score = score_file(&rel_str, symbols.len());
        entries.push(FileEntry {
            rel_path: rel_str,
            symbols,
            score,
        });
    }

    if entries.is_empty() {
        return String::new();
    }

    // Highest score first, deterministic alphabetical tie-breaker.
    entries.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.rel_path.cmp(&b.rel_path)));

    // Keep top entries within the char budget, then sort selected entries alphabetically
    // for a clean, byte-stable table of contents.
    let mut selected: Vec<FileEntry> = Vec::new();
    let mut used = 0usize;
    let total_files = entries.len();
    for entry in entries {
        let rendered_len = entry.rel_path.len()
            + 4
            + entry.symbols.iter().map(|s| s.len() + 2).sum::<usize>();
        if used + rendered_len > max_chars && !selected.is_empty() {
            continue;
        }
        used += rendered_len;
        selected.push(entry);
        if used >= max_chars {
            break;
        }
    }
    selected.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let mut out = String::with_capacity(used + 64);
    for entry in &selected {
        out.push_str(&entry.rel_path);
        out.push_str("\n  ");
        out.push_str(&entry.symbols.join(", "));
        out.push('\n');
    }
    if total_files > selected.len() {
        out.push_str(&format!(
            "… (+{} more source files; call `repo_map` on a subdir for details)\n",
            total_files - selected.len()
        ));
    }
    out
}

#[derive(Debug, Clone, Copy)]
enum Lang {
    Rust,
    TsJs,
    Python,
    Go,
    CLike,
}

fn detect_lang(path: &Path) -> Option<Lang> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("rs") {
        Some(Lang::Rust)
    } else if ext.eq_ignore_ascii_case("ts")
        || ext.eq_ignore_ascii_case("tsx")
        || ext.eq_ignore_ascii_case("js")
        || ext.eq_ignore_ascii_case("jsx")
        || ext.eq_ignore_ascii_case("mjs")
        || ext.eq_ignore_ascii_case("cjs")
    {
        Some(Lang::TsJs)
    } else if ext.eq_ignore_ascii_case("py") {
        Some(Lang::Python)
    } else if ext.eq_ignore_ascii_case("go") {
        Some(Lang::Go)
    } else if ext.eq_ignore_ascii_case("swift")
        || ext.eq_ignore_ascii_case("java")
        || ext.eq_ignore_ascii_case("kt")
        || ext.eq_ignore_ascii_case("c")
        || ext.eq_ignore_ascii_case("h")
        || ext.eq_ignore_ascii_case("cpp")
        || ext.eq_ignore_ascii_case("hpp")
    {
        Some(Lang::CLike)
    } else {
        None
    }
}

fn should_skip_rel(rel: &str) -> bool {
    rel.contains("/target/")
        || rel.starts_with("target/")
        || rel.contains("/node_modules/")
        || rel.starts_with("node_modules/")
        || rel.contains("/dist/")
        || rel.contains("/build/")
        || rel.contains("/vendor/")
        || rel.ends_with(".min.js")
        || rel.ends_with(".d.ts")
}

fn score_file(rel: &str, sym_count: usize) -> usize {
    let depth = rel.matches('/').count();
    let mut score = sym_count.min(20) * 3;
    score += 12usize.saturating_sub(depth * 2);
    let file_name = Path::new(rel)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(
        file_name,
        "main.rs" | "lib.rs" | "mod.rs" | "index.ts" | "index.js" | "app.ts" | "main.py" | "main.go"
    ) {
        score += 20;
    }
    if rel.contains("/tests/") || rel.starts_with("tests/") || file_name.contains("_test.") {
        score = score.saturating_sub(15);
    }
    score
}

fn extract_symbols(content: &str, lang: Lang) -> Vec<String> {
    let mut out = Vec::new();
    for line in content.lines() {
        if out.len() >= MAX_SYMBOLS_PER_FILE {
            break;
        }
        let trimmed = line.trim_start();
        if trimmed.is_empty()
            || trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            continue;
        }
        if let Some(sym) = match lang {
            Lang::Rust => extract_rust_symbol(trimmed),
            Lang::TsJs => extract_ts_symbol(trimmed),
            Lang::Python => extract_python_symbol(line),
            Lang::Go => extract_go_symbol(trimmed),
            Lang::CLike => extract_clike_symbol(trimmed),
        } {
            if !out.contains(&sym) {
                out.push(sym);
            }
        }
    }
    out
}

fn take_ident(s: &str) -> Option<&str> {
    let s = s.trim_start();
    let end = s
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(s.len());
    let ident = &s[..end];
    if ident.is_empty() || ident.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        None
    } else {
        Some(ident)
    }
}

fn extract_rust_symbol(line: &str) -> Option<String> {
    let mut s = line;
    if let Some(rest) = s.strip_prefix("pub(crate) ") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix("pub(super) ") {
        s = rest;
    } else if let Some(rest) = s.strip_prefix("pub ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("async ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("unsafe ") {
        s = rest;
    }
    for (kw, tag) in [
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("trait ", "trait"),
        ("fn ", "fn"),
        ("type ", "type"),
        ("mod ", "mod"),
    ] {
        if let Some(rest) = s.strip_prefix(kw) {
            let ident = take_ident(rest)?;
            // Skip unit-test helper functions to keep the map focused on API symbols.
            if tag == "fn" && ident.starts_with("test_") {
                return None;
            }
            return Some(format!("{tag} {ident}"));
        }
    }
    None
}

fn extract_ts_symbol(line: &str) -> Option<String> {
    let mut s = line;
    if let Some(rest) = s.strip_prefix("export ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("default ") {
        s = rest;
    }
    if let Some(rest) = s.strip_prefix("async ") {
        s = rest;
    }
    for (kw, tag) in [
        ("class ", "class"),
        ("interface ", "interface"),
        ("type ", "type"),
        ("enum ", "enum"),
        ("function ", "fn"),
    ] {
        if let Some(rest) = s.strip_prefix(kw) {
            let ident = take_ident(rest)?;
            return Some(format!("{tag} {ident}"));
        }
    }
    if line.starts_with("export const ") {
        let rest = line.strip_prefix("export const ")?;
        let ident = take_ident(rest)?;
        return Some(format!("const {ident}"));
    }
    None
}

fn extract_python_symbol(line: &str) -> Option<String> {
    // Only top-level definitions (zero leading indentation) to avoid noisy inner helpers.
    if line.starts_with(' ') || line.starts_with('\t') {
        return None;
    }
    let s = line.strip_prefix("async ").unwrap_or(line);
    if let Some(rest) = s.strip_prefix("class ") {
        return Some(format!("class {}", take_ident(rest)?));
    }
    if let Some(rest) = s.strip_prefix("def ") {
        let ident = take_ident(rest)?;
        if ident.starts_with('_') && !ident.starts_with("__") {
            return None;
        }
        return Some(format!("def {ident}"));
    }
    None
}

fn extract_go_symbol(line: &str) -> Option<String> {
    if let Some(rest) = line.strip_prefix("type ") {
        return Some(format!("type {}", take_ident(rest)?));
    }
    if let Some(rest) = line.strip_prefix("func ") {
        let rest = if let Some(after_recv) = rest.strip_prefix('(') {
            after_recv.split_once(')').map(|(_, r)| r.trim_start())?
        } else {
            rest
        };
        return Some(format!("func {}", take_ident(rest)?));
    }
    None
}

fn extract_clike_symbol(line: &str) -> Option<String> {
    let mut s = line;
    for prefix in ["public ", "private ", "internal ", "open ", "final ", "static "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest;
        }
    }
    for (kw, tag) in [
        ("class ", "class"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("protocol ", "protocol"),
        ("interface ", "interface"),
        ("func ", "func"),
    ] {
        if let Some(rest) = s.strip_prefix(kw) {
            return Some(format!("{tag} {}", take_ident(rest)?));
        }
    }
    None
}

/// Read-only `repo_map` tool for on-demand repository / subdirectory symbol mapping.
#[derive(Debug, Default, Clone)]
pub struct RepoMapTool;

impl RepoMapTool {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl ToolTrait for RepoMapTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "repo_map".to_string(),
            description: "Build a fast, compact symbol map of the repository or a subdirectory \
                          (files + key functions/structs/classes), respecting .gitignore. Useful \
                          for instant codebase orientation before reading specific files."
                .to_string(),
            parameters: object_schema(
                json!({
                    "path": { "type": "string", "description": "Subdirectory or root path to map (default cwd)" },
                    "max_chars": { "type": "integer", "minimum": 400, "maximum": 12000, "description": "Character budget for the map (default 3600)" }
                }),
                &[],
            ),
            risk: ToolRisk::ReadOnly,
            category: "search".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let target: PathBuf = match opt_nonempty(&args, "path") {
            Some(p) => resolve(ctx, &p),
            None => ctx.cwd.clone(),
        };
        let max_chars = opt_u64(&args, "max_chars", DEFAULT_REPO_MAP_CHARS as u64)
            .clamp(400, 12_000) as usize;
        let target_clone = target.clone();
        let map = tokio::task::spawn_blocking(move || build_repo_map(&target_clone, max_chars))
            .await
            .unwrap_or_default();
        if map.is_empty() {
            return Ok(ToolOutput::ok(format!(
                "repo_map: no indexed source files found under {}",
                target.display()
            )));
        }
        Ok(ToolOutput::ok(map).with_metadata(json!({
            "root": target.display().to_string(),
            "max_chars": max_chars,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_compact_rust_and_ts_symbol_map() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(
            dir.path().join("src/main.rs"),
            "pub struct App {}\npub async fn run_server() {}\nfn helper() {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("src/ui.ts"),
            "export interface Theme {}\nexport function renderView() {}\n",
        )
        .unwrap();

        let map = build_repo_map(dir.path(), 3600);
        assert!(map.contains("src/main.rs"), "{map}");
        assert!(map.contains("struct App"), "{map}");
        assert!(map.contains("fn run_server"), "{map}");
        assert!(map.contains("src/ui.ts"), "{map}");
        assert!(map.contains("interface Theme"), "{map}");
        assert!(map.contains("fn renderView"), "{map}");
    }

    #[test]
    fn respects_character_budget() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        for i in 0..30 {
            std::fs::write(
                dir.path().join(format!("src/mod_{i:02}.rs")),
                format!("pub struct Thing{i} {{}}\npub fn compute_{i}() {{}}\n"),
            )
            .unwrap();
        }
        let map = build_repo_map(dir.path(), 400);
        assert!(map.len() < 650, "map should stay tightly bounded: {}", map.len());
        assert!(map.contains("more source files"), "{map}");
    }
}
