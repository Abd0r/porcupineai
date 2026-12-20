//! `capability_search`: read-only discovery over the registry's tool
//! definitions (shared via `Arc<RwLock<Vec<ToolDefinition>>>`), a small
//! embedded skill catalog and on-disk `SKILL.md` files.

use crate::util::{object_schema, opt_nonempty, opt_u64};
use async_trait::async_trait;
use porcupine_core::{Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

/// A built-in skill entry.
#[derive(Debug, Clone)]
pub struct SkillEntry {
    pub name: &'static str,
    pub description: &'static str,
    pub use_when: &'static str,
    pub body: &'static str,
}

/// Small embedded skill catalog used by `capability_search`.
pub const SKILLS: &[SkillEntry] = &[
    SkillEntry {
        name: "planning",
        description: "Build and maintain a verifiable plan with the `plan` tool.",
        use_when: "multi-step work, ambiguous scope, or when progress must be tracked and verified",
        body: "1. Call plan action=create with a concise goal and concrete, testable steps.\n\
               2. plan action=start on the step you are working on.\n\
               3. Do the work, then plan action=verify with concrete evidence (commands run, files read, test output).\n\
               4. plan action=complete only after verify. Use block/fail with a note when stuck.\n\
               5. plan action=revise when scope changes; cancel/skip steps that no longer apply.\n\
               Never mark a step done without evidence.",
    },
    SkillEntry {
        name: "research",
        description: "Gather external evidence with web_search, web_extract and the literature store.",
        use_when: "questions about facts, papers, APIs or anything outside the workspace",
        body: "1. web_search with a focused query (free cascade: SearXNG/Brave/DDG/Wikipedia/Mojeek).\n\
               2. web_extract a promising URL for cleaned text.\n\
               3. literature action=add to record papers (with DOI and evidence grade A-D).\n\
               4. literature action=verify checks the DOI against Crossref/OpenAlex; snowball finds related work.\n\
               Cite URLs and DOIs in your answer; never invent sources.",
    },
    SkillEntry {
        name: "code-review",
        description: "Review diffs for correctness, safety and maintainability before reporting.",
        use_when: "after implementing a change and before claiming it is done",
        body: "1. read the changed files and their callers (grep for symbols).\n\
               2. Run the project's checks (cargo check/test/clippy) through bash.\n\
               3. Look for: unhandled errors, panics (unwrap/expect), resource leaks, missing tests, dead code.\n\
               4. Record the commands and their output as plan evidence.",
    },
    SkillEntry {
        name: "debugging",
        description: "Reproduce, isolate and fix a defect methodically.",
        use_when: "a test fails, a command errors, or behavior does not match expectations",
        body: "1. Reproduce with the smallest command; capture the exact error.\n\
               2. read the relevant code paths; grep for the failing symbol.\n\
               3. Form a hypothesis and test it with bash (no blind edits).\n\
               4. Fix, then re-run the reproduction and the full test suite.\n\
               5. Add a regression test when the bug was not covered.",
    },
    SkillEntry {
        name: "experiments",
        description: "Track training/evaluation runs with the experiments ledger and compare deltas.",
        use_when: "tuning parameters or evaluating model changes over multiple runs",
        body: "1. experiments action=append with name, params and metrics (numbers).\n\
               2. experiments action=list to see runs; action=show for details.\n\
               3. experiments action=compare to get a table of deltas and percent changes.\n\
               Keep metric names consistent so comparisons line up.",
    },
    SkillEntry {
        name: "refactoring",
        description: "Restructure code safely in small, verified steps.",
        use_when: "renaming, extracting modules, or changing APIs across files",
        body: "1. grep/find to map every usage.\n\
               2. edit one file at a time with exact, unique old_text.\n\
               3. Compile after each batch (bash: cargo check).\n\
               4. Add a plan step per file group so progress is visible.",
    },
];

/// Split a query into lowercased terms, dropping empty items.
fn terms(query: &str) -> Vec<String> {
    query
        .split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

fn score(haystack: &str, ts: &[String]) -> usize {
    let lower = haystack.to_ascii_lowercase();
    ts.iter().filter(|t| lower.contains(t.as_str())).count()
}

/// A skill discovered on disk from a `SKILL.md` file.
///
/// Mirrors `porcupine_agent::resources::Skill` so this crate stays independent
/// of `porcupine-agent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiskSkill {
    pub name: String,
    pub description: String,
    /// Path of the `SKILL.md` file.
    pub path: PathBuf,
    /// Directory containing the skill.
    pub base_dir: PathBuf,
    /// Full markdown body (frontmatter stripped).
    pub body: String,
    /// `global` for `$PORCUPINE_RS_HOME/skills`, `workspace` for a trusted
    /// project's `.porcupine/skills`.
    pub origin: String,
}

/// Directory name of the per-workspace Porcupine config.
const WORKSPACE_CONFIG_DIR: &str = ".porcupine";
/// File name of a skill document.
const SKILL_FILE_NAME: &str = "SKILL.md";
/// Depth guard for recursive skill discovery.
const MAX_SKILL_DEPTH: usize = 8;

/// Recursively discover `SKILL.md` files under `root`.
///
/// A directory containing `SKILL.md` is treated as a skill root and is not
/// searched further; `node_modules`, `target` and dot-directories are skipped.
pub fn scan_disk_skills(root: &Path, origin: &str) -> Vec<DiskSkill> {
    let mut out = Vec::new();
    if !root.is_dir() {
        return out;
    }
    scan_disk_skills_recursive(root, origin, 0, &mut out);
    out
}

fn scan_disk_skills_recursive(dir: &Path, origin: &str, depth: usize, out: &mut Vec<DiskSkill>) {
    if depth > MAX_SKILL_DEPTH {
        return;
    }
    let skill_file = dir.join(SKILL_FILE_NAME);
    if skill_file.is_file() {
        if let Ok(raw) = std::fs::read_to_string(&skill_file) {
            let parsed = parse_disk_skill(&raw, &skill_file);
            out.push(DiskSkill {
                name: parsed.name,
                description: parsed.description,
                base_dir: dir.to_path_buf(),
                path: skill_file,
                body: parsed.body,
                origin: origin.to_string(),
            });
        }
        return;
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
            if path.is_dir() {
                Some(path)
            } else {
                None
            }
        })
        .collect();
    subdirs.sort();
    for sub in subdirs {
        scan_disk_skills_recursive(&sub, origin, depth + 1, out);
    }
}

/// Parsed `SKILL.md` contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDiskSkill {
    pub name: String,
    pub description: String,
    pub body: String,
}

/// Parse a `SKILL.md` document: `---`-delimited frontmatter for `name` /
/// `description` plus the full markdown body. Falls back to the parent
/// directory name and the first heading (or first line) when absent.
pub fn parse_disk_skill(raw: &str, path: &Path) -> ParsedDiskSkill {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let (frontmatter, body) = split_frontmatter(text);
    let mut name = String::new();
    let mut description = String::new();
    if let Some(fm) = frontmatter {
        for (key, value) in frontmatter_pairs(fm) {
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
        description = first_heading_or_line(body);
    }
    ParsedDiskSkill {
        name: name.trim().to_string(),
        description: description.trim().to_string(),
        body: body.trim().to_string(),
    }
}

fn split_frontmatter(text: &str) -> (Option<&str>, &str) {
    let Some(first_end) = text.find('\n') else {
        return (None, text);
    };
    if text[..first_end].trim() != "---" {
        return (None, text);
    }
    let rest = &text[first_end + 1..];
    let mut offset = 0usize;
    for line in rest.split_inclusive('\n') {
        if line.trim_end_matches(['\r', '\n']).trim() == "---" {
            let fm = &rest[..offset];
            let body = &rest[offset + line.len()..];
            return (Some(fm), body);
        }
        offset += line.len();
    }
    (None, text)
}

fn frontmatter_pairs(fm: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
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
        if matches!(value.as_str(), "|" | ">" | "|-" | ">-" | "|+") {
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
        let (first, last) = (bytes[0], bytes[bytes.len() - 1]);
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
        return crate::util::truncate_chars(trimmed, 200);
    }
    String::new()
}

/// Resolve the state directory: explicit `home` if given, else
/// `$PORCUPINE_RS_HOME`, else `$HOME/.porcupine-rs`.
pub fn resolve_home_dir(home: Option<&Path>) -> PathBuf {
    if let Some(home) = home {
        return home.to_path_buf();
    }
    porcupine_core::Config::resolve_home_dir()
}

/// True when `workspace` is listed in `trusted` (component-wise match after
/// canonicalization, with a lexical fallback for paths that do not exist).
pub fn is_workspace_trusted(workspace: &Path, trusted: &[String]) -> bool {
    let ws = normalize_path(workspace);
    trusted
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .any(|entry| {
            let entry = normalize_path(Path::new(entry));
            ws == entry || ws.starts_with(&entry)
        })
}

fn normalize_path(path: &Path) -> PathBuf {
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

/// Discover on-disk skills from `home` and (when trusted) `workspace`.
///
/// * `home/skills/**/SKILL.md`
/// * `workspace/.porcupine/skills/**/SKILL.md` when `trusted` lists `workspace`
///
/// Global skills win name collisions.
pub fn discover_disk_skills(
    home: &Path,
    workspace: Option<&Path>,
    trusted: &[String],
) -> Vec<DiskSkill> {
    let mut skills: Vec<DiskSkill> = scan_disk_skills(&home.join("skills"), "global");
    if let Some(ws) = workspace {
        if is_workspace_trusted(ws, trusted) {
            for skill in
                scan_disk_skills(&ws.join(WORKSPACE_CONFIG_DIR).join("skills"), "workspace")
            {
                if !skills
                    .iter()
                    .any(|s| s.name.eq_ignore_ascii_case(&skill.name))
                {
                    skills.push(skill);
                }
            }
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    skills
}

/// Global handles to the disk-skill store of every live
/// [`CapabilitySearchTool`]. `ToolRegistry::core()` constructs its capability
/// tool internally, so the CLI cannot reach it by value; this hook lets a
/// single call index disk skills into whichever capability tool the registry
/// owns without changing `registry.rs`.
/// Shared handle to one capability tool's disk-skill list.
type DiskSkillHandle = Arc<RwLock<Vec<DiskSkill>>>;

fn disk_skill_hooks() -> &'static RwLock<Vec<DiskSkillHandle>> {
    static HOOKS: std::sync::OnceLock<RwLock<Vec<DiskSkillHandle>>> = std::sync::OnceLock::new();
    HOOKS.get_or_init(|| RwLock::new(Vec::new()))
}

fn register_disk_skill_hook(handle: DiskSkillHandle) {
    let mut hooks = disk_skill_hooks()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    if !hooks.iter().any(|h| Arc::ptr_eq(h, &handle)) {
        hooks.push(handle);
    }
}

/// Index on-disk `SKILL.md` skills into every live [`CapabilitySearchTool`].
///
/// This is the call the CLI makes once at startup (and after `/trust`): it
/// covers the capability tool created internally by `ToolRegistry::core()`
/// even though the CLI never holds it by value. Returns the number of skills
/// indexed.
pub fn index_disk_skills_globally(
    home_dir: &Path,
    workspace: Option<&Path>,
    trusted: &[String],
) -> usize {
    let skills = discover_disk_skills(home_dir, workspace, trusted);
    let count = skills.len();
    let hooks: Vec<DiskSkillHandle> = disk_skill_hooks()
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    for handle in hooks {
        *handle.write().unwrap_or_else(|e| e.into_inner()) = skills.clone();
    }
    count
}

#[derive(Debug, Clone)]
pub struct CapabilitySearchTool {
    tools: Arc<RwLock<Vec<ToolDefinition>>>,
    /// Skills discovered on disk (`SKILL.md`). Empty by default so existing
    /// behavior is unchanged until [`CapabilitySearchTool::with_disk_skills`]
    /// or [`CapabilitySearchTool::index_disk_skills`] is called.
    disk_skills: DiskSkillHandle,
}

impl Default for CapabilitySearchTool {
    fn default() -> Self {
        Self::new_empty()
    }
}

impl CapabilitySearchTool {
    /// Empty shared catalog (will be populated by the registry).
    pub fn new_empty() -> Self {
        let tools: Arc<RwLock<Vec<ToolDefinition>>> = Arc::new(RwLock::new(Vec::new()));
        crate::registry::register_capability_catalog(Arc::clone(&tools));
        let disk_skills: DiskSkillHandle = Arc::new(RwLock::new(Vec::new()));
        register_disk_skill_hook(Arc::clone(&disk_skills));
        Self { tools, disk_skills }
    }

    /// Build sharing an existing catalog.
    pub fn with_shared(tools: Arc<RwLock<Vec<ToolDefinition>>>) -> Self {
        let disk_skills: DiskSkillHandle = Arc::new(RwLock::new(Vec::new()));
        register_disk_skill_hook(Arc::clone(&disk_skills));
        Self { tools, disk_skills }
    }

    /// Build from a static snapshot of definitions.
    pub fn from_definitions(defs: Vec<ToolDefinition>) -> Self {
        let disk_skills: DiskSkillHandle = Arc::new(RwLock::new(Vec::new()));
        register_disk_skill_hook(Arc::clone(&disk_skills));
        Self {
            tools: Arc::new(RwLock::new(defs)),
            disk_skills,
        }
    }

    /// Attach on-disk skills discovered from `home_dir` (and `workspace` when
    /// trusted) so `capability_search` can list, search and view them.
    ///
    /// Cheap: only scans `SKILL.md` files; returns `self` for chaining.
    pub fn with_disk_skills(
        self,
        home_dir: &Path,
        workspace: Option<&Path>,
        trusted: &[String],
    ) -> Self {
        let skills = discover_disk_skills(home_dir, workspace, trusted);
        *self.disk_skills.write().unwrap_or_else(|e| e.into_inner()) = skills;
        self
    }

    /// Re-scan disk skills in place (e.g. after `/trust` or a skill install).
    pub fn index_disk_skills(
        &self,
        home_dir: &Path,
        workspace: Option<&Path>,
        trusted: &[String],
    ) -> usize {
        let skills = discover_disk_skills(home_dir, workspace, trusted);
        let count = skills.len();
        *self.disk_skills.write().unwrap_or_else(|e| e.into_inner()) = skills;
        count
    }

    /// Register a pre-built list of disk skills (useful in tests and for
    /// callers that already loaded resources).
    pub fn with_skill_list(self, skills: Vec<DiskSkill>) -> Self {
        *self.disk_skills.write().unwrap_or_else(|e| e.into_inner()) = skills;
        self
    }

    /// Snapshot of the indexed disk skills.
    pub fn disk_skills(&self) -> Vec<DiskSkill> {
        self.disk_skills
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// The shared handle the registry keeps up to date.
    pub fn shared_catalog(&self) -> Arc<RwLock<Vec<ToolDefinition>>> {
        Arc::clone(&self.tools)
    }

    fn tools_snapshot(&self) -> Vec<ToolDefinition> {
        self.tools.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl ToolTrait for CapabilitySearchTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "capability_search".to_string(),
            description: "Discover available tools and skills. action=list shows the catalog, \
                          action=search matches tool descriptions and the built-in skill catalog, \
                          action=view shows one skill's full instructions."
                .to_string(),
            parameters: object_schema(
                serde_json::json!({
                    "action": { "type": "string", "enum": ["search", "list", "view"], "description": "list = catalog overview; search = match tools/skills; view = show one skill's instructions (default search)" },
                    "query": { "type": "string", "description": "Search terms, or the exact skill name for action=view" },
                    "kind": { "type": "string", "enum": ["tool", "skill", "all"], "description": "Filter for list/search (default all)" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 50, "description": "Max results (default 20, max 50)" },
                    "include_schema": { "type": "boolean", "description": "Include parameter JSON schemas for matched tools (default true when <= 6 tools match)" }
                }),
                &[],
            ),
            risk: ToolRisk::ReadOnly,
            category: "meta".to_string(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let _ = ctx;
        let action = opt_nonempty(&args, "action")
            .unwrap_or_else(|| "search".to_string())
            .to_ascii_lowercase();
        let kind = opt_nonempty(&args, "kind")
            .unwrap_or_else(|| "all".to_string())
            .to_ascii_lowercase();
        if !matches!(kind.as_str(), "all" | "tool" | "skill") {
            return Ok(ToolOutput::error(format!(
                "capability_search: invalid kind `{kind}` (expected tool|skill|all)"
            )));
        }
        let limit = opt_u64(&args, "limit", 20).clamp(1, 50) as usize;
        let query = opt_nonempty(&args, "query");
        let include_schema = args.get("include_schema").and_then(|v| v.as_bool());

        match action.as_str() {
            "list" => Ok(self.list(&kind, limit)),
            "search" => Ok(self.search(&kind, query.as_deref().unwrap_or(""), limit, include_schema)),
            "view" => Ok(self.view(query.as_deref(), &kind)),
            other => Ok(ToolOutput::error(format!(
                "capability_search: unknown action `{other}` (expected search|list|view)"
            ))),
        }
    }
}

impl CapabilitySearchTool {
    fn list(&self, kind: &str, limit: usize) -> ToolOutput {
        let tools = self.tools_snapshot();
        let mut out = String::new();
        let mut listed_tools = 0usize;
        let mut listed_skills = 0usize;
        if kind == "all" || kind == "tool" {
            out.push_str(&format!("TOOLS ({})\n", tools.len()));
            for t in tools.iter().take(limit) {
                out.push_str(&format!(
                    "- {} [{}] {}\n",
                    t.name,
                    t.category,
                    crate::util::truncate_chars(&t.description, 110)
                ));
                listed_tools += 1;
            }
        }
        let disk = self.disk_skills();
        if kind == "all" || kind == "skill" {
            out.push_str(&format!("SKILLS ({})\n", SKILLS.len() + disk.len()));
            for s in SKILLS.iter().take(limit) {
                out.push_str(&format!("- {} — {}\n", s.name, s.description));
                listed_skills += 1;
            }
            for s in disk.iter().take(limit) {
                out.push_str(&format!(
                    "- {} — {} ({}) [disk]\n",
                    s.name,
                    crate::util::truncate_chars(&s.description, 160),
                    s.path.display()
                ));
                listed_skills += 1;
            }
        }
        ToolOutput::ok(out).with_metadata(serde_json::json!({
            "action": "list",
            "count": listed_tools + listed_skills,
            "tools": listed_tools,
            "skills": listed_skills,
            "disk_skills": disk.len(),
        }))
    }

    fn search(
        &self,
        kind: &str,
        query: &str,
        limit: usize,
        include_schema: Option<bool>,
    ) -> ToolOutput {
        let ts = terms(query);
        let tools = self.tools_snapshot();
        let mut scored_tools: Vec<(usize, &ToolDefinition)> = Vec::new();
        if kind == "all" || kind == "tool" {
            for t in &tools {
                let hay = format!("{} {} {}", t.name, t.description, t.category);
                let s = if ts.is_empty() { 1 } else { score(&hay, &ts) };
                if s > 0 {
                    scored_tools.push((s, t));
                }
            }
            scored_tools.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        }
        let mut scored_skills: Vec<(usize, &SkillEntry)> = Vec::new();
        if kind == "all" || kind == "skill" {
            for s in SKILLS {
                let hay = format!("{} {} {}", s.name, s.description, s.use_when);
                let sc = if ts.is_empty() { 1 } else { score(&hay, &ts) };
                if sc > 0 {
                    scored_skills.push((sc, s));
                }
            }
            scored_skills.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(b.1.name)));
        }
        let disk = self.disk_skills();
        let mut scored_disk: Vec<(usize, &DiskSkill)> = Vec::new();
        if kind == "all" || kind == "skill" {
            for s in &disk {
                let hay = format!("{} {}", s.name, s.description);
                let sc = if ts.is_empty() { 1 } else { score(&hay, &ts) };
                if sc > 0 {
                    scored_disk.push((sc, s));
                }
            }
            scored_disk.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.name.cmp(&b.1.name)));
        }
        let total = scored_tools.len() + scored_skills.len() + scored_disk.len();
        if total == 0 {
            let msg = if query.trim().is_empty() {
                "capability_search: no tools or skills available".to_string()
            } else {
                format!("capability_search: no matches for `{query}`")
            };
            return ToolOutput::ok(msg).with_metadata(serde_json::json!({
                "action": "search",
                "count": 0,
                "tools": [],
                "skills": [],
            }));
        }
        let mut out = String::new();
        let mut tool_names = Vec::new();
        let mut skill_names = Vec::new();
        let mut shown = 0usize;
        let show_schema = include_schema.unwrap_or(scored_tools.len() <= 6);
        for (_, t) in &scored_tools {
            if shown >= limit {
                break;
            }
            if show_schema {
                let schema = serde_json::to_string(&t.parameters).unwrap_or_else(|_| "{}".into());
                out.push_str(&format!(
                    "tool  {} [{}] {} | params: {}\n",
                    t.name,
                    t.category,
                    crate::util::truncate_chars(&t.description, 160),
                    crate::util::truncate_chars(&schema, 600)
                ));
            } else {
                out.push_str(&format!(
                    "tool  {} [{}] {}\n",
                    t.name,
                    t.category,
                    crate::util::truncate_chars(&t.description, 160)
                ));
            }
            tool_names.push(t.name.clone());
            shown += 1;
        }
        for (_, s) in &scored_skills {
            if shown >= limit {
                break;
            }
            out.push_str(&format!(
                "skill {} — {} (use when: {})\n",
                s.name, s.description, s.use_when
            ));
            skill_names.push(s.name.to_string());
            shown += 1;
        }
        for (_, s) in &scored_disk {
            if shown >= limit {
                break;
            }
            out.push_str(&format!(
                "skill {} — {} — {}\n",
                s.name,
                crate::util::truncate_chars(&s.description, 160),
                s.path.display()
            ));
            skill_names.push(s.name.clone());
            shown += 1;
        }
        ToolOutput::ok(out).with_metadata(serde_json::json!({
            "action": "search",
            "count": total,
            "tools": tool_names,
            "skills": skill_names,
        }))
    }

    fn view(&self, query: Option<&str>, kind: &str) -> ToolOutput {
        let Some(name) = query.map(|q| q.trim()) else {
            return ToolOutput::error(
                "capability_search: view requires `query` with a skill or tool name",
            );
        };
        let wanted = name.to_ascii_lowercase();
        let wanted = wanted.strip_prefix("skill:").unwrap_or(&wanted).to_string();
        if kind == "all" || kind == "skill" {
            if let Some(skill) = SKILLS.iter().find(|s| s.name.eq_ignore_ascii_case(&wanted)) {
                let text = format!(
                    "# {}\n{}\n\nUse when: {}\n\n{}\n",
                    skill.name, skill.description, skill.use_when, skill.body
                );
                return ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "action": "view",
                    "kind": "skill",
                    "name": skill.name,
                    "source": "builtin",
                }));
            }
            let disk = self.disk_skills();
            if let Some(skill) = disk.iter().find(|s| s.name.eq_ignore_ascii_case(&wanted)) {
                let text = format!(
                    "# {}\n{}\n\nLocation: {}\n\n{}\n",
                    skill.name,
                    skill.description,
                    skill.path.display(),
                    skill.body
                );
                return ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "action": "view",
                    "kind": "skill",
                    "name": skill.name,
                    "source": "disk",
                    "path": skill.path.display().to_string(),
                }));
            }
        }
        if kind == "all" || kind == "tool" {
            if let Some(tool) = self
                .tools_snapshot()
                .into_iter()
                .find(|t| t.name.to_ascii_lowercase() == wanted)
            {
                let text = format!(
                    "# tool {}\ncategory: {}\nrisk: {:?}\n{}\n\nparameters:\n{}\n",
                    tool.name,
                    tool.category,
                    tool.risk,
                    tool.description,
                    serde_json::to_string_pretty(&tool.parameters).unwrap_or_default()
                );
                return ToolOutput::ok(text).with_metadata(serde_json::json!({
                    "action": "view",
                    "kind": "tool",
                    "name": tool.name,
                }));
            }
        }
        let mut available: Vec<String> = SKILLS.iter().map(|s| s.name.to_string()).collect();
        available.extend(self.disk_skills().into_iter().map(|s| s.name));
        available.extend(self.tools_snapshot().into_iter().map(|t| t.name));
        ToolOutput::error(format!(
            "capability_search: no capability named `{name}`; available: [{}]",
            available.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;

    fn def(name: &str, desc: &str, category: &str) -> ToolDefinition {
        ToolDefinition {
            name: name.to_string(),
            description: desc.to_string(),
            parameters: serde_json::json!({"type": "object", "properties": {}}),
            risk: ToolRisk::ReadOnly,
            category: category.to_string(),
        }
    }

    async fn call(tool: &CapabilitySearchTool, args: serde_json::Value) -> ToolOutput {
        let ctx = test_cwd(std::path::Path::new("."));
        tool.execute(args, &ctx).await.unwrap()
    }

    #[tokio::test]
    async fn list_returns_tools_and_skills() {
        let tool = CapabilitySearchTool::from_definitions(vec![
            def("read", "Read a file with line numbers", "filesystem"),
            def("bash", "Run a shell command", "execution"),
        ]);
        let out = call(&tool, serde_json::json!({"action": "list"})).await;
        assert!(!out.is_error);
        assert!(out.content.contains("TOOLS (2)"));
        assert!(out.content.contains("SKILLS ("));
        assert!(out.content.contains("- read [filesystem]"));
        assert!(out.content.contains("- planning"));
        let meta = out.metadata.unwrap();
        assert_eq!(meta["tools"], 2);
        assert_eq!(meta["skills"], SKILLS.len());

        let tools_only = call(&tool, serde_json::json!({"action": "list", "kind": "tool"})).await;
        assert!(tools_only.content.contains("TOOLS (2)"));
        assert!(!tools_only.content.contains("SKILLS ("));
    }

    #[tokio::test]
    async fn search_matches_by_name_and_description() {
        let shared = Arc::new(RwLock::new(vec![
            def("read", "Read a text file", "filesystem"),
            def("grep", "Search file contents with a regex", "search"),
            def("plan", "Maintain a structured plan", "plan"),
        ]));
        let tool = CapabilitySearchTool::with_shared(Arc::clone(&shared));
        let out = call(
            &tool,
            serde_json::json!({"action": "search", "query": "regex"}),
        )
        .await;
        assert!(!out.is_error);
        assert!(out.content.contains("tool  grep"), "{}", out.content);
        assert_eq!(
            out.metadata.clone().unwrap()["tools"],
            serde_json::json!(["grep"])
        );

        // Shared catalog updates are visible live.
        shared
            .write()
            .unwrap()
            .push(def("web_search", "Search the web", "research"));
        let out = call(
            &tool,
            serde_json::json!({"action": "search", "query": "web"}),
        )
        .await;
        assert!(out.content.contains("tool  web_search"), "{}", out.content);

        let skill_hit = call(
            &tool,
            serde_json::json!({"action": "search", "query": "planning"}),
        )
        .await;
        assert!(
            skill_hit.content.contains("skill planning"),
            "{}",
            skill_hit.content
        );

        let none = call(
            &tool,
            serde_json::json!({"action": "search", "query": "zzzznotfound"}),
        )
        .await;
        assert!(!none.is_error);
        assert!(none.content.contains("no matches"));
        assert_eq!(none.metadata.clone().unwrap()["count"], 0);
    }

    #[tokio::test]
    async fn search_respects_kind_and_limit() {
        let tool = CapabilitySearchTool::from_definitions(vec![
            def("read", "Read a text file", "filesystem"),
            def("write", "Write a text file", "filesystem"),
        ]);
        let skills_only = call(
            &tool,
            serde_json::json!({"action": "search", "query": "file", "kind": "skill"}),
        )
        .await;
        assert!(skills_only.metadata.clone().unwrap()["tools"]
            .as_array()
            .unwrap()
            .is_empty());
        let limited = call(
            &tool,
            serde_json::json!({"action": "search", "query": "file", "limit": 1}),
        )
        .await;
        let total = limited.metadata.clone().unwrap()["count"].as_u64().unwrap();
        assert!(total >= 2, "{}", limited.content);
        assert_eq!(limited.content.lines().count(), 1);
        let bad_kind = call(
            &tool,
            serde_json::json!({"action": "list", "kind": "banana"}),
        )
        .await;
        assert!(bad_kind.is_error);
    }

    #[tokio::test]
    async fn view_shows_skill_body_and_tool_definition() {
        let tool = CapabilitySearchTool::from_definitions(vec![def(
            "read",
            "Read a text file",
            "filesystem",
        )]);
        let skill = call(
            &tool,
            serde_json::json!({"action": "view", "query": "research"}),
        )
        .await;
        assert!(!skill.is_error, "{}", skill.content);
        assert!(skill.content.contains("# research"));
        assert!(skill.content.contains("web_search"));
        assert_eq!(skill.metadata.unwrap()["kind"], "skill");

        let prefixed = call(
            &tool,
            serde_json::json!({"action": "view", "query": "skill:planning"}),
        )
        .await;
        assert!(prefixed.content.contains("# planning"));

        let tool_view = call(
            &tool,
            serde_json::json!({"action": "view", "query": "read", "kind": "tool"}),
        )
        .await;
        assert!(!tool_view.is_error, "{}", tool_view.content);
        assert!(tool_view.content.contains("parameters:"));
        assert_eq!(tool_view.metadata.unwrap()["kind"], "tool");

        let missing = call(
            &tool,
            serde_json::json!({"action": "view", "query": "nope"}),
        )
        .await;
        assert!(missing.is_error);
        assert!(missing.content.contains("no capability named"));
        assert!(missing.content.contains("planning"));

        let no_query = call(&tool, serde_json::json!({"action": "view"})).await;
        assert!(no_query.is_error);
    }

    fn write_file(root: &std::path::Path, rel: &str, content: &str) {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[tokio::test]
    async fn disk_skills_are_indexed_with_path() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let ws = tmp.path().join("ws");
        write_file(
            &home,
            "skills/deploy/SKILL.md",
            "---\nname: deploy\ndescription: Ship the release safely\n---\n1. test\n2. ship\n",
        );
        write_file(
            &home,
            "skills/nested/core/SKILL.md",
            "---\nname: core-skill\ndescription: Nested core skill\n---\nbody\n",
        );
        write_file(
            &ws,
            ".porcupine/skills/proj/SKILL.md",
            "---\nname: proj-skill\ndescription: Project local skill\n---\nbody\n",
        );

        // Untrusted workspace: only the global skills appear.
        let tool =
            CapabilitySearchTool::from_definitions(vec![def("read", "Read a file", "filesystem")])
                .with_disk_skills(&home, Some(&ws), &[]);
        assert_eq!(tool.disk_skills().len(), 2);

        let out = call(
            &tool,
            serde_json::json!({"action": "list", "kind": "skill"}),
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        assert!(
            out.content.contains("deploy — Ship the release safely"),
            "{}",
            out.content
        );
        assert!(out.content.contains("SKILL.md"), "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["disk_skills"], 2);
        assert_eq!(meta["skills"], SKILLS.len() + 2);
        assert!(!out.content.contains("proj-skill"), "{}", out.content);

        // Trusted workspace adds the project skill.
        let trusted = vec![ws.to_string_lossy().to_string()];
        let tool = tool.with_disk_skills(&home, Some(&ws), &trusted);
        assert_eq!(tool.disk_skills().len(), 3);

        let found = call(
            &tool,
            serde_json::json!({"action": "search", "query": "release"}),
        )
        .await;
        assert!(!found.is_error, "{}", found.content);
        assert!(found.content.contains("skill deploy"), "{}", found.content);
        assert!(found.content.contains("SKILL.md"), "{}", found.content);
        let meta = found.metadata.unwrap();
        let names = meta["skills"].as_array().unwrap();
        assert!(names.iter().any(|n| n == "deploy"), "{names:?}");

        let viewed = call(
            &tool,
            serde_json::json!({"action": "view", "query": "deploy"}),
        )
        .await;
        assert!(!viewed.is_error, "{}", viewed.content);
        assert!(viewed.content.contains("# deploy"), "{}", viewed.content);
        assert!(viewed.content.contains("Location:"), "{}", viewed.content);
        assert!(viewed.content.contains("1. test"), "{}", viewed.content);
        let vmeta = viewed.metadata.unwrap();
        assert_eq!(vmeta["source"], "disk");
        assert!(vmeta["path"].as_str().unwrap().ends_with("SKILL.md"));
    }

    #[tokio::test]
    async fn disk_skill_index_can_be_refreshed_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let tool = CapabilitySearchTool::from_definitions(vec![]);
        assert_eq!(tool.index_disk_skills(&home, None, &[]), 0);

        write_file(
            &home,
            "skills/late/SKILL.md",
            "---\nname: late\ndescription: Added after startup\n---\nbody\n",
        );
        assert_eq!(tool.index_disk_skills(&home, None, &[]), 1);
        let out = call(
            &tool,
            serde_json::json!({"action": "search", "query": "late"}),
        )
        .await;
        assert!(out.content.contains("skill late"), "{}", out.content);
    }

    #[test]
    fn disk_skill_frontmatter_and_fallbacks() {
        let parsed = parse_disk_skill(
            "---\nname: \"quoted-name\"\ndescription: 'single quoted'\n---\n# H\nbody\n",
            std::path::Path::new("/tmp/skills/dirname/SKILL.md"),
        );
        assert_eq!(parsed.name, "quoted-name");
        assert_eq!(parsed.description, "single quoted");
        assert!(parsed.body.starts_with("# H"));

        // No frontmatter: parent dir name + first heading.
        let parsed = parse_disk_skill(
            "## Fallback heading\nrest\n",
            std::path::Path::new("/tmp/skills/parent-dir/SKILL.md"),
        );
        assert_eq!(parsed.name, "parent-dir");
        assert_eq!(parsed.description, "Fallback heading");

        // Folded block scalar description.
        let parsed = parse_disk_skill(
            "---\nname: folded\ndescription: >\n  line one\n  line two\n---\nbody\n",
            std::path::Path::new("/tmp/skills/x/SKILL.md"),
        );
        assert_eq!(parsed.description, "line one line two");
    }

    #[tokio::test]
    async fn global_hook_indexes_disk_skills_into_registry_capability_tool() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        write_file(
            &home,
            "skills/glob/SKILL.md",
            "---\nname: glob-skill\ndescription: Reached through the global hook\n---\nbody\n",
        );

        // `ToolRegistry::core()` builds the capability tool internally, so the
        // global hook is the only way to reach it.
        let registry = crate::registry::ToolRegistry::core();
        assert_eq!(index_disk_skills_globally(&home, None, &[]), 1);

        let ctx = test_cwd(tmp.path());
        let listed = registry
            .execute(
                "capability_search",
                serde_json::json!({"action": "list", "kind": "skill"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(listed.content.contains("glob-skill"), "{}", listed.content);
        let found = registry
            .execute(
                "capability_search",
                serde_json::json!({"action": "search", "query": "global hook"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(found.content.contains("glob-skill"), "{}", found.content);
        // Reset so other tests in this process see a clean hook list.
        let empty = tempfile::tempdir().unwrap();
        index_disk_skills_globally(empty.path(), None, &[]);
    }

    #[tokio::test]
    async fn unknown_action_errors() {
        let tool = CapabilitySearchTool::new_empty();
        let out = call(&tool, serde_json::json!({"action": "destroy"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("unknown action"));
    }
}
