//! Project context loading and skill discovery.
//!
//! Mirrors the TypeScript resource loader (`core/resource-loader.ts`,
//! `core/skills.ts`, `core/trust-manager.ts`) in a smaller, dependency-free
//! form:
//!
//! * Always-on identity layers from the state directory
//!   (`$PORCUPINE_RS_HOME/{AGENTS,PERSONALITY,PROMPT}.md`), in that order.
//! * Workspace context (`<workspace>/AGENTS.md`, `<workspace>/.porcupine/AGENTS.md`)
//!   only when the workspace is listed in [`Config::trusted_projects`].
//! * Durable memory files written by the `memory` tool
//!   (`$PORCUPINE_RS_HOME/memory/{USER,MEMORY}.md`), in that order — see
//!   [`MEMORY_CONTEXT_FILES`]. They are loaded unconditionally (they are the
//!   user's own state directory, not a workspace file), after the identity
//!   layers and workspace docs, and before the skill index.
//! * `SKILL.md` files under `<home>/skills/**` and, when trusted,
//!   `<workspace>/.porcupine/skills/**`. Each file carries YAML-ish
//!   frontmatter (`name`, `description`) plus the full markdown body.
//!
//! Nothing here writes to disk: loading is a pure read so the runtime can
//! re-run it after `/trust`.

use porcupine_core::Config;
use std::path::{Path, PathBuf};

/// Context file names loaded from the state directory, in order.
pub const GLOBAL_CONTEXT_FILES: &[&str] = &["AGENTS.md", "PERSONALITY.md", "PROMPT.md"];
/// Directory (under the state dir) holding the durable memory files.
pub const MEMORY_DIR: &str = "memory";
/// Memory file names, in prompt order: user profile, agent notes, learned lessons.
pub const MEMORY_CONTEXT_FILES: &[&str] = &["USER.md", "MEMORY.md", "LEARNING.md"];
/// Directory name of the per-workspace Porcupine config.
pub const WORKSPACE_CONFIG_DIR: &str = ".porcupine";
/// File name of a skill document.
pub const SKILL_FILE_NAME: &str = "SKILL.md";
/// Maximum characters a skill description may have in the prompt index.
pub const MAX_SKILL_DESCRIPTION_CHARS: usize = 180;

/// Where a loaded file came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceOrigin {
    /// Always-on identity layer under the state directory.
    Global,
    /// Project-level document of a trusted workspace.
    Workspace,
    /// Durable memory file under `<home>/memory/` (written by the `memory`
    /// tool and injected into the system prompt every turn).
    Memory,
    /// Discovered `SKILL.md` file.
    Skill,
}

impl ResourceOrigin {
    /// Short stable machine-readable label.
    pub fn label(&self) -> &'static str {
        match self {
            ResourceOrigin::Global => "global",
            ResourceOrigin::Workspace => "workspace",
            ResourceOrigin::Memory => "memory",
            ResourceOrigin::Skill => "skill",
        }
    }
}

/// One loaded context document (AGENTS.md / PERSONALITY.md / PROMPT.md).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextDoc {
    /// Role this document plays, e.g. `AGENTS.md` or `PERSONALITY.md`.
    pub kind: String,
    pub path: PathBuf,
    pub content: String,
    pub origin: ResourceOrigin,
}

impl ContextDoc {
    /// Heading used when rendering this document into the system prompt.
    ///
    /// Memory documents use a dedicated heading so the model can tell durable
    /// facts apart from identity/workspace instructions:
    /// `Memory: memory/USER.md (/path/to/USER.md)`.
    pub fn heading(&self) -> String {
        match self.origin {
            ResourceOrigin::Memory => {
                format!("Memory: {} ({})", self.kind, self.path.display())
            }
            _ => format!("Context: {} ({})", self.kind, self.path.display()),
        }
    }
}

/// One discovered skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// Full path of the `SKILL.md` file.
    pub path: PathBuf,
    /// Directory containing the skill (for resolving relative paths in the body).
    pub base_dir: PathBuf,
    /// Full markdown body with the frontmatter stripped.
    pub body: String,
    pub origin: ResourceOrigin,
}

/// Everything loaded for one workspace.
#[derive(Debug, Clone, Default)]
pub struct LoadedResources {
    /// State directory the global layer was read from.
    pub home_dir: PathBuf,
    /// Workspace that was inspected.
    pub workspace: PathBuf,
    /// Whether the workspace is trusted (its AGENTS.md / skills may load).
    pub workspace_trusted: bool,
    /// True when a workspace context file exists but was skipped because the
    /// workspace is not trusted. The CLI uses this to suggest `/trust`.
    pub skipped_untrusted_workspace: bool,
    /// Context documents in render order: global identity layers, then
    /// trusted-workspace docs, then the durable memory files
    /// (`memory/USER.md`, `memory/MEMORY.md`).
    pub docs: Vec<ContextDoc>,
    /// Discovered skills, sorted by name.
    pub skills: Vec<Skill>,
}

impl LoadedResources {
    /// Paths of every loaded context document.
    pub fn context_paths(&self) -> Vec<PathBuf> {
        self.docs.iter().map(|d| d.path.clone()).collect()
    }

    /// The durable memory documents that were loaded, in prompt order.
    pub fn memory_docs(&self) -> Vec<&ContextDoc> {
        self.docs
            .iter()
            .filter(|d| d.origin == ResourceOrigin::Memory)
            .collect()
    }

    /// Skill names in index order.
    pub fn skill_names(&self) -> Vec<String> {
        self.skills.iter().map(|s| s.name.clone()).collect()
    }

    /// Look up a skill by name (case-insensitive, an optional `skill:` prefix
    /// is tolerated).
    pub fn resolve_skill(&self, name: &str) -> Option<&Skill> {
        let wanted = name.trim();
        let wanted = wanted.strip_prefix("skill:").unwrap_or(wanted);
        if wanted.is_empty() {
            return None;
        }
        self.skills
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(wanted))
    }

    /// Expand a `/skill:<name> <rest>` command into the full skill body plus
    /// the remaining user text.
    ///
    /// Returns `None` when `input` is not a `/skill:` command, or when the
    /// named skill is unknown. Empty `rest` expands to the body alone.
    pub fn expand_skill_prompt(&self, input: &str) -> Option<String> {
        let trimmed = input.trim_start();
        let rest = trimmed
            .strip_prefix("/skill:")
            .or_else(|| trimmed.strip_prefix("/skill "))?;
        let (name, tail) = match rest.find(char::is_whitespace) {
            Some(idx) => (&rest[..idx], rest[idx..].trim()),
            None => (rest, ""),
        };
        let skill = self.resolve_skill(name)?;
        Some(format_skill_invocation(skill, tail))
    }

    /// Compact skill index for the system prompt: `name — description (path)`.
    pub fn skill_index(&self) -> String {
        if self.skills.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for skill in &self.skills {
            out.push_str(&format!(
                "- {} — {} ({})\n",
                skill.name,
                truncate_chars(&skill.description, MAX_SKILL_DESCRIPTION_CHARS),
                skill.path.display()
            ));
        }
        out
    }

    /// Context documents rendered as markdown sections with file-origin headings.
    pub fn render_context(&self) -> String {
        let mut out = String::new();
        for doc in &self.docs {
            let body = doc.content.trim();
            if body.is_empty() {
                continue;
            }
            out.push_str(&format!("\n## {}\n", doc.heading()));
            out.push_str(body);
            out.push('\n');
        }
        out
    }

    /// The context + skill sections appended to the runtime's base prompt.
    ///
    /// Section order is: identity layers (`Context: AGENTS.md …`), trusted
    /// workspace docs, durable memory files (`Memory: memory/USER.md …` and
    /// `Memory: memory/MEMORY.md …`) and finally the skill index. Memory files
    /// are ordinary context documents with a `Memory:` heading, so they inherit
    /// the same trimming/blank-skipping rules.
    ///
    /// Returns an empty string when nothing was loaded, so the base prompt is
    /// unchanged for a clean state directory.
    pub fn render_prompt_sections(&self) -> String {
        let mut out = String::new();
        out.push_str(&self.render_context());
        if !self.skills.is_empty() {
            out.push_str("\n## Skills\n");
            out.push_str(
                "On real work, call `capability_search` first to pick the best skill, then \
read that SKILL.md. Invoke one explicitly with `/skill:<name>`; when a skill mentions a \
relative path, resolve it against the skill directory.\n\n",
            );
            out.push_str(&self.skill_index());
        }
        out
    }
}

/// Render a skill invocation body for `/skill:<name>`.
pub fn format_skill_invocation(skill: &Skill, rest: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# skill: {}\n{}\n\n",
        skill.name, skill.description
    ));
    out.push_str(skill.body.trim());
    if !rest.is_empty() {
        out.push_str("\n\n---\n\n");
        out.push_str(rest);
    }
    out.push('\n');
    out
}

// ---------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------

/// Load global context, trusted-workspace context and disk skills for
/// `workspace`, using the state directory from `cfg.home_dir`.
pub fn load_resources(cfg: &Config, workspace: &Path) -> LoadedResources {
    load_resources_from(cfg, workspace)
}

/// Alias kept for readability at call sites that think in terms of the
/// resolved directory rather than the full [`Config`].
pub fn load_resources_from(cfg: &Config, workspace: &Path) -> LoadedResources {
    let home_dir = cfg.home_dir.clone();
    let workspace = workspace.to_path_buf();
    let trusted = is_workspace_trusted(cfg, &workspace);

    let mut resources = LoadedResources {
        home_dir: home_dir.clone(),
        workspace: workspace.clone(),
        workspace_trusted: trusted,
        skipped_untrusted_workspace: false,
        docs: Vec::new(),
        skills: Vec::new(),
    };

    // 1. Global identity layer, in order, missing files skipped.
    for name in GLOBAL_CONTEXT_FILES {
        push_doc(&mut resources, &home_dir, name, ResourceOrigin::Global);
    }
    for extra in ["SYSTEM.md", "APPEND_SYSTEM.md"] {
        push_doc(&mut resources, &home_dir, extra, ResourceOrigin::Global);
    }

    // 2. Workspace layer (including ancestor AGENTS.md / CLAUDE.md up to git
    //    root, outermost first), only when trusted.
    let project_dir = workspace.join(WORKSPACE_CONFIG_DIR);
    let mut ancestor_dirs: Vec<PathBuf> = Vec::new();
    let mut cursor = workspace.as_path();
    for _ in 0..5 {
        ancestor_dirs.push(cursor.to_path_buf());
        if cursor.join(".git").exists() {
            break;
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent == cursor || parent == home_dir.as_path() {
            break;
        }
        cursor = parent;
    }
    ancestor_dirs.reverse();
    let mut seen_paths = std::collections::HashSet::new();
    for dir in &ancestor_dirs {
        for file_name in ["AGENTS.md", "CLAUDE.md"] {
            let full = dir.join(file_name);
            if !seen_paths.insert(full.clone()) {
                continue;
            }
            if trusted {
                push_doc(&mut resources, dir, file_name, ResourceOrigin::Workspace);
            } else if is_readable_file(&full) {
                resources.skipped_untrusted_workspace = true;
            }
        }
    }
    for file_name in ["AGENTS.md", "CLAUDE.md", "SYSTEM.md", "APPEND_SYSTEM.md"] {
        let full = project_dir.join(file_name);
        if !seen_paths.insert(full.clone()) {
            continue;
        }
        if trusted {
            push_doc(
                &mut resources,
                &project_dir,
                file_name,
                ResourceOrigin::Workspace,
            );
        } else if is_readable_file(&full) {
            resources.skipped_untrusted_workspace = true;
        }
    }

    // 3. Durable memory files under `<home>/memory/`, in prompt order.
    //    These live in the user's own state directory, so they load
    //    unconditionally (no trust gate).
    let memory_dir = home_dir.join(MEMORY_DIR);
    for name in MEMORY_CONTEXT_FILES {
        push_doc(&mut resources, &memory_dir, name, ResourceOrigin::Memory);
    }

    // 4. Skills: global first, then the trusted workspace (first name wins).
    let mut skills: Vec<Skill> = Vec::new();
    for skill in scan_skills_dir(&home_dir.join("skills"), ResourceOrigin::Global) {
        push_skill(&mut skills, skill);
    }
    if trusted {
        for skill in scan_skills_dir(&project_dir.join("skills"), ResourceOrigin::Workspace) {
            push_skill(&mut skills, skill);
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    resources.skills = skills;

    resources
}

fn push_doc(resources: &mut LoadedResources, dir: &Path, file_name: &str, origin: ResourceOrigin) {
    let path = dir.join(file_name);
    let Some(content) = read_text(&path) else {
        return;
    };
    let kind = origin_kind(dir, file_name, origin);
    resources.docs.push(ContextDoc {
        kind,
        path,
        content,
        origin,
    });
}

/// Human-facing label for a context document: bare file name for the global
/// layer, `<dir>/<file>` for workspace documents.
fn origin_kind(dir: &Path, file_name: &str, origin: ResourceOrigin) -> String {
    match origin {
        ResourceOrigin::Memory => format!("{MEMORY_DIR}/{file_name}"),
        ResourceOrigin::Workspace => {
            let dir_name = dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if dir_name.is_empty() {
                file_name.to_string()
            } else {
                format!("{dir_name}/{file_name}")
            }
        }
        _ => file_name.to_string(),
    }
}

fn push_skill(skills: &mut Vec<Skill>, skill: Skill) {
    if skills
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(&skill.name))
    {
        return;
    }
    skills.push(skill);
}

/// True when `workspace` matches (or lives inside) an entry of
/// `cfg.trusted_projects`. Both sides are canonicalized with a lexical
/// fallback for paths that do not exist yet.
pub fn is_workspace_trusted(cfg: &Config, workspace: &Path) -> bool {
    let ws = normalize_path(workspace);
    cfg.trusted_projects
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .any(|entry| {
            let trusted = normalize_path(Path::new(entry));
            ws == trusted || ws.starts_with(&trusted)
        })
}

/// Canonicalize when possible, otherwise normalize `.`/`..` lexically.
pub fn normalize_path(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn is_readable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file())
        .unwrap_or(false)
}

fn read_text(path: &Path) -> Option<String> {
    if !is_readable_file(path) {
        return None;
    }
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(e) => {
            tracing::warn!("failed to read {}: {e}", path.display());
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Skill discovery
// ---------------------------------------------------------------------------

/// Recursively discover `SKILL.md` files under `root`.
///
/// Rules (matching the TS loader): a directory containing `SKILL.md` is a
/// skill root and is not searched further; `node_modules` and dot-directories
/// are skipped; symlinked directories are followed with a depth guard.
pub fn scan_skills_dir(root: &Path, origin: ResourceOrigin) -> Vec<Skill> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return out;
    }
    scan_recursive(root, origin, 0, &mut out);
    out
}

const MAX_SKILL_DEPTH: usize = 8;

fn scan_recursive(dir: &Path, origin: ResourceOrigin, depth: usize, out: &mut Vec<Skill>) {
    if depth > MAX_SKILL_DEPTH {
        return;
    }
    let skill_file = dir.join(SKILL_FILE_NAME);
    if is_readable_file(&skill_file) {
        if let Some(skill) = load_skill_file(&skill_file, origin) {
            out.push(skill);
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') || name == "node_modules" || name == "target" {
                return None;
            }
            let path = entry.path();
            // `Path::is_dir` follows symlinks; broken links return false.
            if path.is_dir() {
                Some(path)
            } else {
                None
            }
        })
        .collect();
    subdirs.sort();
    for sub in subdirs {
        scan_recursive(&sub, origin, depth + 1, out);
    }
}

/// Parse one `SKILL.md` file: frontmatter for `name`/`description`, full body.
pub fn load_skill_file(path: &Path, origin: ResourceOrigin) -> Option<Skill> {
    let raw = read_text(path)?;
    let parsed = parse_skill_markdown(&raw, path);
    Some(Skill {
        name: parsed.name,
        description: parsed.description,
        path: path.to_path_buf(),
        base_dir: path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf(),
        body: parsed.body,
        origin,
    })
}

/// Result of parsing a skill document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSkill {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// Parse a skill document: YAML-ish frontmatter (`name`, `description`)
/// delimited by `---` lines plus the markdown body.
///
/// Falls back to the parent directory name for `name` and to the first
/// markdown heading (or first non-empty line) for `description`.
pub fn parse_skill_markdown(raw: &str, path: &Path) -> ParsedSkill {
    let (frontmatter, body) = split_frontmatter(raw);
    let mut name = String::new();
    let mut description = String::new();
    if let Some(fm) = frontmatter {
        for (key, value) in parse_frontmatter_pairs(fm) {
            match key.as_str() {
                "name" => name = value,
                "description" => description = value,
                _ => {}
            }
        }
    }
    if name.trim().is_empty() {
        name = path
            .parent()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "skill".to_string());
    }
    if description.trim().is_empty() {
        description = first_heading_or_line(&body);
    }
    ParsedSkill {
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        body: body.trim().to_string(),
    }
}

/// Split a leading `---` delimited frontmatter block from the body.
pub fn split_frontmatter(raw: &str) -> (Option<&str>, String) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = text.split_inclusive('\n');
    let first = match lines.next() {
        Some(l) => l,
        None => return (None, String::new()),
    };
    if first.trim_end_matches(['\r', '\n']).trim() != "---" {
        return (None, text.to_string());
    }
    let rest_start = first.len();
    let rest = &text[rest_start..];
    // Find the closing `---` line.
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.trim() == "---" {
            let fm = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (Some(fm), body.to_string());
        }
        offset += line.len();
    }
    // Unterminated frontmatter: treat the whole file as body.
    (None, text.to_string())
}

/// Parse simple `key: value` pairs from a frontmatter block. Handles quoted
/// values, block scalars (`|` / `>`) and skips nested structures/lists.
pub fn parse_frontmatter_pairs(fm: &str) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    let lines: Vec<&str> = fm.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            // Nested value of a key we ignore.
            continue;
        }
        let Some(colon) = trimmed.find(':') else {
            continue;
        };
        let key = trimmed[..colon]
            .trim()
            .trim_matches(['"', '\''])
            .to_string();
        let mut value = trimmed[colon + 1..].trim().to_string();
        if key.is_empty() {
            continue;
        }
        if value == "|" || value == ">" || value == "|-" || value == ">-" || value == "|+" {
            let folded = value.starts_with('>');
            let mut block: Vec<String> = Vec::new();
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() {
                    block.push(String::new());
                    i += 1;
                    continue;
                }
                if !(next.starts_with(' ') || next.starts_with('\t')) {
                    break;
                }
                block.push(next.trim().to_string());
                i += 1;
            }
            while block.last().map(|s| s.is_empty()).unwrap_or(false) {
                block.pop();
            }
            value = if folded {
                block.join(" ")
            } else {
                block.join("\n")
            };
        } else {
            value = unquote(&value);
        }
        pairs.push((key, value));
        // Skip an indented block belonging to ignored keys (lists/maps).
        while i < lines.len() {
            let next = lines[i];
            if next.trim().is_empty()
                || next.starts_with(' ')
                || next.starts_with('\t')
                || next.trim_start().starts_with("- ")
            {
                i += 1;
            } else {
                break;
            }
        }
    }
    pairs
}

fn unquote(value: &str) -> String {
    let v = value.trim();
    if v.len() >= 2 {
        let bytes = v.as_bytes();
        let first = bytes[0];
        let last = bytes[bytes.len() - 1];
        if (first == b'"' && last == b'"') || (first == b'\'' && last == b'\'') {
            let inner = &v[1..v.len() - 1];
            return if first == b'"' {
                inner
                    .replace("\\n", "\n")
                    .replace("\\\"", "\"")
                    .replace("\\\\", "\\")
            } else {
                inner.replace("''", "'")
            };
        }
    }
    v.to_string()
}

fn first_heading_or_line(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('#') {
            let text = rest.trim_start_matches('#').trim();
            if !text.is_empty() {
                return text.to_string();
            }
        }
        return truncate_chars(trimmed, 200);
    }
    String::new()
}

/// Truncate to `max` characters, appending `…` when shortened.
pub fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// Self-cleaning temp dir (no external dev-dependency required).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = std::env::temp_dir().join(format!(
                "porcupine-res-{tag}-{}-{}-{}",
                std::process::id(),
                n,
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
            ));
            fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cfg_for(home: &Path, workspace: &Path, trusted: &[&Path]) -> Config {
        Config {
            home_dir: home.to_path_buf(),
            cwd: workspace.to_path_buf(),
            trusted_projects: trusted
                .iter()
                .map(|p| p.to_string_lossy().to_string())
                .collect(),
            ..Config::default()
        }
    }

    #[test]
    fn loads_global_context_files_in_order() {
        let home = TempDir::new("home-order");
        let ws = TempDir::new("ws-order");
        home.write("AGENTS.md", "# AGENTS global\n");
        home.write("PERSONALITY.md", "# PERSONALITY\n");
        home.write("PROMPT.md", "# PROMPT\n");

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());

        let kinds: Vec<&str> = res.docs.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds, vec!["AGENTS.md", "PERSONALITY.md", "PROMPT.md"]);
        assert!(res.docs.iter().all(|d| d.origin == ResourceOrigin::Global));
        assert!(res.docs[0].content.contains("AGENTS global"));
        assert!(!res.workspace_trusted);
        assert!(!res.skipped_untrusted_workspace);

        let rendered = res.render_prompt_sections();
        let a = rendered.find("Context: AGENTS.md").unwrap();
        let p = rendered.find("Context: PERSONALITY.md").unwrap();
        let m = rendered.find("Context: PROMPT.md").unwrap();
        assert!(a < p && p < m, "{rendered}");
    }

    #[test]
    fn missing_global_files_are_skipped_silently() {
        let home = TempDir::new("home-missing");
        let ws = TempDir::new("ws-missing");
        home.write("PROMPT.md", "# only prompt\n");

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());
        assert_eq!(res.docs.len(), 1);
        assert_eq!(res.docs[0].kind, "PROMPT.md");
    }

    #[test]
    fn untrusted_workspace_agents_is_skipped_and_reported() {
        let home = TempDir::new("home-untrusted");
        let ws = TempDir::new("ws-untrusted");
        ws.write("AGENTS.md", "# PROJECT CONTEXT\nsecret\n");
        ws.write(".porcupine/AGENTS.md", "# DEEP CONTEXT\n");
        ws.write(
            ".porcupine/skills/web/SKILL.md",
            "---\nname: web\ndescription: Web skill\n---\nbody\n",
        );

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());

        assert!(!res.workspace_trusted);
        assert!(res.skipped_untrusted_workspace);
        assert!(!res.render_prompt_sections().contains("PROJECT CONTEXT"));
        assert!(res.skills.is_empty(), "{:?}", res.skills);
    }

    #[test]
    fn trusted_workspace_loads_agents_and_skills() {
        let home = TempDir::new("home-trusted");
        let ws = TempDir::new("ws-trusted");
        ws.write("AGENTS.md", "# PROJECT CONTEXT\n");
        ws.write(".porcupine/AGENTS.md", "# PORCUPINE CONTEXT\n");
        ws.write(
            ".porcupine/skills/web-search/SKILL.md",
            "---\nname: web-search\ndescription: \"Pick a web backend\"\n---\n# web-search\nDo the search.\n",
        );
        home.write(
            "skills/nested/deep/core/SKILL.md",
            "---\nname: core-skill\ndescription: Core skill body\n---\nCore body\n",
        );

        let cfg = cfg_for(home.path(), ws.path(), &[ws.path()]);
        let res = load_resources(&cfg, ws.path());

        assert!(res.workspace_trusted);
        assert!(!res.skipped_untrusted_workspace);
        let kinds: Vec<&str> = res.docs.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds.len(), 2, "{kinds:?}");
        assert!(kinds[0].ends_with("/AGENTS.md"), "{kinds:?}");
        assert_eq!(kinds[1], ".porcupine/AGENTS.md");
        let rendered = res.render_prompt_sections();
        assert!(rendered.contains("PROJECT CONTEXT"), "{rendered}");
        assert!(rendered.contains("PORCUPINE CONTEXT"), "{rendered}");
        assert!(
            rendered.contains("Context: .porcupine/AGENTS.md ("),
            "{rendered}"
        );
        assert_eq!(res.skill_names(), vec!["core-skill", "web-search"]);
        assert!(
            rendered.contains("web-search — Pick a web backend"),
            "{rendered}"
        );
        assert!(rendered.contains("SKILL.md"), "{rendered}");
    }

    #[test]
    fn trust_matching_is_component_wise_not_prefix_only() {
        let home = TempDir::new("home-prefix");
        let parent = TempDir::new("ws-parent");
        let child = TempDir::new("ws-child");
        // parent is trusted; child lives elsewhere.
        let cfg = cfg_for(home.path(), child.path(), &[parent.path()]);
        let res = load_resources(&cfg, child.path());
        assert!(!res.workspace_trusted);

        // same path with a trailing `.` still matches
        let dotted = parent.path().join(".");
        let cfg2 = cfg_for(home.path(), &dotted, &[parent.path()]);
        assert!(is_workspace_trusted(&cfg2, &dotted));
    }

    #[test]
    fn parses_skill_frontmatter_and_falls_back_for_quoted_and_hash() {
        let path = Path::new("/tmp/skills/code-review/SKILL.md");
        let raw = "---\nname: \"code-review\"\ndescription: 'Review diffs; be strict'\nstack: rust\ntags:\n  - one\n  - two\n---\n\n# Heading\nBody text here.\n";
        let parsed = parse_skill_markdown(raw, path);
        assert_eq!(parsed.name, "code-review");
        assert_eq!(parsed.description, "Review diffs; be strict");
        assert!(parsed.body.starts_with("# Heading"));
        assert!(parsed.body.contains("Body text here."));

        // No frontmatter → parent dir name + first heading.
        let raw2 = "## First heading\nmore body\n";
        let parsed2 = parse_skill_markdown(raw2, path);
        assert_eq!(parsed2.name, "code-review");
        assert_eq!(parsed2.description, "First heading");
        assert_eq!(parsed2.body, "## First heading\nmore body");

        // Unterminated frontmatter is treated as body.
        let parsed3 = parse_skill_markdown("---\nname: nope\nbody\n", path);
        assert_eq!(parsed3.name, "code-review");
    }

    #[test]
    fn block_scalar_description_is_parsed() {
        let raw = "---\nname: blocky\ndescription: >\n  folded first line\n  and second line\n---\nbody\n";
        let parsed = parse_skill_markdown(raw, Path::new("/tmp/blocky/SKILL.md"));
        assert_eq!(parsed.name, "blocky");
        assert_eq!(parsed.description, "folded first line and second line");
        assert_eq!(parsed.body, "body");
    }

    #[test]
    fn expands_skill_command_into_body_plus_rest() {
        let home = TempDir::new("home-expand");
        let ws = TempDir::new("ws-expand");
        home.write(
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Ship safely\n---\n1. Run tests.\n2. Deploy.\n",
        );

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());

        let expanded = res.expand_skill_prompt("/skill:deploy now please").unwrap();
        assert!(expanded.contains("# skill: deploy"), "{expanded}");
        assert!(expanded.contains("1. Run tests."), "{expanded}");
        assert!(expanded.contains("now please"), "{expanded}");

        let bare = res.expand_skill_prompt("/skill:deploy").unwrap();
        assert!(bare.contains("2. Deploy."));
        assert!(!bare.contains("---"));

        assert!(res.expand_skill_prompt("/skill:nope").is_none());
        assert!(res.expand_skill_prompt("hello world").is_none());
        assert!(res.resolve_skill("DEPLOY").is_some());
        assert!(res.resolve_skill("skill:deploy").is_some());
    }

    #[test]
    fn skill_discovery_ignores_node_modules_and_dot_dirs() {
        let home = TempDir::new("home-scan");
        home.write(
            "skills/one/SKILL.md",
            "---\nname: one\ndescription: One\n---\nbody\n",
        );
        home.write(
            "skills/node_modules/pkg/SKILL.md",
            "---\nname: dep\ndescription: Dep\n---\nbody\n",
        );
        home.write(
            "skills/.hidden/SKILL.md",
            "---\nname: hidden\ndescription: Hidden\n---\nbody\n",
        );
        // A dir with SKILL.md stops recursion below it.
        home.write(
            "skills/outer/SKILL.md",
            "---\nname: outer\ndescription: Outer\n---\nbody\n",
        );
        home.write(
            "skills/outer/inner/SKILL.md",
            "---\nname: inner\ndescription: Inner\n---\nbody\n",
        );

        let found = scan_skills_dir(&home.path().join("skills"), ResourceOrigin::Global);
        let names: Vec<&str> = found.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["one", "outer"]);
        assert!(found[0].body.contains("body"));
        assert_eq!(found[0].base_dir, home.path().join("skills/one"));
    }

    #[test]
    fn workspace_skill_shadows_global_with_same_name() {
        let home = TempDir::new("home-shadow");
        let ws = TempDir::new("ws-shadow");
        home.write(
            "skills/dup/SKILL.md",
            "---\nname: dup\ndescription: global dup\n---\nGLOBAL\n",
        );
        ws.write(
            ".porcupine/skills/dup/SKILL.md",
            "---\nname: dup\ndescription: project dup\n---\nPROJECT\n",
        );
        let cfg = cfg_for(home.path(), ws.path(), &[ws.path()]);
        let res = load_resources(&cfg, ws.path());
        assert_eq!(res.skills.len(), 1);
        assert_eq!(res.skills[0].description, "global dup");
    }

    #[test]
    fn nonexistent_workspace_does_not_panic() {
        let home = TempDir::new("home-ghost");
        let ghost = TempDir::new("ws-ghost").path().join("does-not-exist");
        let cfg = cfg_for(home.path(), &ghost, &[]);
        let res = load_resources(&cfg, &ghost);
        assert!(!res.workspace_trusted);
        assert!(res.docs.is_empty());
    }

    // -----------------------------------------------------------------
    // Durable memory injection (`<home>/memory/{USER,MEMORY}.md`)
    // -----------------------------------------------------------------

    #[test]
    fn memory_files_are_loaded_and_rendered_after_context_docs() {
        let home = TempDir::new("home-memory");
        let ws = TempDir::new("ws-memory");
        home.write("AGENTS.md", "# AGENTS global\n");
        home.write(
            "memory/USER.md",
            "# USER\n\n- [preference:rust] prefers Rust over Go\n",
        );
        home.write(
            "memory/MEMORY.md",
            "# MEMORY\n\n- repo uses cargo nextest\n",
        );
        home.write(
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Ship safely\n---\nbody\n",
        );

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());

        let kinds: Vec<&str> = res.docs.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(
            kinds,
            vec!["AGENTS.md", "memory/USER.md", "memory/MEMORY.md"],
            "{kinds:?}"
        );
        let origins: Vec<ResourceOrigin> = res.docs.iter().map(|d| d.origin).collect();
        assert_eq!(
            origins,
            vec![
                ResourceOrigin::Global,
                ResourceOrigin::Memory,
                ResourceOrigin::Memory
            ]
        );
        assert_eq!(ResourceOrigin::Memory.label(), "memory");
        assert_eq!(res.memory_docs().len(), 2);
        assert!(res
            .context_paths()
            .iter()
            .any(|p| p.ends_with("memory/USER.md")));

        let rendered = res.render_prompt_sections();
        assert!(rendered.contains("prefers Rust over Go"), "{rendered}");
        assert!(rendered.contains("repo uses cargo nextest"), "{rendered}");
        // Memory uses its own `Memory:` heading and is ordered after the
        // identity layer and before the skill index.
        let global = rendered.find("## Context: AGENTS.md").unwrap();
        let user = rendered.find("## Memory: memory/USER.md").unwrap();
        let mem = rendered.find("## Memory: memory/MEMORY.md").unwrap();
        let skills = rendered.find("## Skills").unwrap();
        assert!(global < user && user < mem && mem < skills, "{rendered}");
    }

    #[test]
    fn missing_memory_files_are_skipped_silently() {
        let home = TempDir::new("home-nomem");
        let ws = TempDir::new("ws-nomem");
        home.write("PROMPT.md", "# only prompt\n");

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());
        assert_eq!(res.docs.len(), 1);
        assert!(res.memory_docs().is_empty());
        let rendered = res.render_prompt_sections();
        assert!(!rendered.contains("Memory:"), "{rendered}");

        // Only USER.md present → only that one doc loads.
        home.write("memory/USER.md", "- one fact\n");
        let res = load_resources(&cfg, ws.path());
        let kinds: Vec<&str> = res.docs.iter().map(|d| d.kind.as_str()).collect();
        assert_eq!(kinds, vec!["PROMPT.md", "memory/USER.md"], "{kinds:?}");
        assert!(res.render_prompt_sections().contains("one fact"));
    }

    #[test]
    fn memory_loads_even_for_untrusted_workspaces_and_empty_files_render_nothing() {
        let home = TempDir::new("home-memuntrusted");
        let ws = TempDir::new("ws-memuntrusted");
        ws.write("AGENTS.md", "# PROJECT CONTEXT\n");
        home.write("memory/MEMORY.md", "- durable fact\n");
        home.write("memory/USER.md", "   \n");

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());
        assert!(res.skipped_untrusted_workspace);
        let kinds: Vec<&str> = res.docs.iter().map(|d| d.kind.as_str()).collect();
        // The untrusted workspace doc is skipped, the memory file still loads.
        assert_eq!(
            kinds,
            vec!["memory/USER.md", "memory/MEMORY.md"],
            "{kinds:?}"
        );

        let rendered = res.render_prompt_sections();
        assert!(rendered.contains("durable fact"), "{rendered}");
        // Whitespace-only memory file contributes no heading.
        assert!(!rendered.contains("Memory: memory/USER.md"), "{rendered}");
        assert!(
            rendered.contains("## Memory: memory/MEMORY.md"),
            "{rendered}"
        );
    }

    #[test]
    fn memory_heading_uses_the_memory_origin_only() {
        let home = TempDir::new("home-memheading");
        let ws = TempDir::new("ws-memheading");
        home.write("memory/USER.md", "- fact\n");
        ws.write("AGENTS.md", "# PROJECT\n");
        let cfg = cfg_for(home.path(), ws.path(), &[ws.path()]);
        let res = load_resources(&cfg, ws.path());

        let doc = res
            .memory_docs()
            .into_iter()
            .next()
            .expect("user memory doc")
            .clone();
        assert!(
            doc.heading().starts_with("Memory: memory/USER.md ("),
            "{}",
            doc.heading()
        );
        let ws_doc = res
            .docs
            .iter()
            .find(|d| d.origin == ResourceOrigin::Workspace)
            .expect("workspace doc");
        assert!(
            ws_doc.heading().starts_with("Context: "),
            "{}",
            ws_doc.heading()
        );
    }

    #[test]
    fn learning_md_is_injected_after_memory_md() {
        let home = TempDir::new("home-learning");
        let ws = TempDir::new("ws-learning");
        home.write("memory/MEMORY.md", "- core note\n");
        home.write("memory/LEARNING.md", "- [build:release] always use --release\n");

        let cfg = cfg_for(home.path(), ws.path(), &[]);
        let res = load_resources(&cfg, ws.path());
        let rendered = res.render_prompt_sections();
        let mem = rendered.find("## Memory: memory/MEMORY.md").unwrap();
        let learn = rendered.find("## Memory: memory/LEARNING.md").unwrap();
        assert!(mem < learn, "{rendered}");
        assert!(rendered.contains("always use --release"), "{rendered}");
    }
}
