//! Native runtime extension loader.
//!
//! Extensions are *manifest driven*: every extension is a directory holding
//! an `extension.json` that declares JSON-schema tools, lifecycle hooks and
//! custom slash commands. Nothing is compiled or interpreted in-process — each
//! capability is an argv command executed as a child process with a JSON
//! stdin/stdout protocol, mirroring the process boundary of the TypeScript
//! extension runtime (`packages/coding-agent/src/core/extensions`).
//!
//! # Discovery
//!
//! [`ExtensionManager::load_all`] scans, in this order:
//!
//! 1. `<home_dir>/extensions/<name>/extension.json` (user installed)
//! 2. every directory in `cfg.extensions.dirs` — both `<dir>/<name>/extension.json`
//!    and a bare `<dir>/extension.json`
//! 3. `<cwd>/.porcupine/extensions/<name>/extension.json` — **only** when the
//!    workspace is trusted ([`is_workspace_trusted`]).
//!
//! When `cfg.extensions.enabled` is `false` nothing is loaded at all
//! ([`ExtensionManager::is_empty`] is then true and [`ExtensionManager::errors`]
//! stays empty). Directory listings are sorted so the load order is
//! deterministic; unreadable directories and invalid manifests never panic —
//! they are skipped and recorded in [`ExtensionManager::errors`].
//!
//! # Protocol
//!
//! * Tools: stdin `{"tool":"<name>","arguments":{...}}`, stdout either
//!   `{"output":"...","is_error":false}` or plain text (taken as the output).
//! * Hooks: stdin `{"hook":"<hook>", "cwd":"...", ...context}`; stdout is the
//!   hook's (truncated) output. Insertion order gives *context* precedence on
//!   key collisions with the manager-provided `hook`/`cwd` keys, so callers can
//!   always override what is sent.
//! * Commands: stdin `{"command":"<name>","args":"<raw args string>"}`.
//!
//! All child processes run with their working directory set to the extension
//! directory, inherit the ambient environment (nothing is injected besides
//! `PORCUPINE_EXTENSION=<name>`), and are killed when they exceed their
//! timeout (30 s by default, overridable through `cfg.extensions.hook_timeout_ms`
//! and per-tool `timeout_ms`).

use async_trait::async_trait;
use porcupine_core::config::Config;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::resources::is_workspace_trusted;

/// Manifest file name inside an extension directory.
pub const MANIFEST_FILE: &str = "extension.json";
/// Default hook / tool timeout when neither the manifest nor the config sets one.
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
/// Maximum number of characters of hook output kept in [`HookOutcome::output`].
pub const MAX_HOOK_OUTPUT_CHARS: usize = 16 * 1024;
/// Maximum number of characters of tool stdout returned to the model.
pub const MAX_TOOL_OUTPUT_CHARS: usize = 64 * 1024;

/// Workspace-relative directory scanned for project-local extensions.
const WORKSPACE_EXTENSIONS_DIR: &str = ".porcupine/extensions";

/// Hook names the runtime knows how to fire, in a stable order.
pub const KNOWN_HOOKS: &[&str] = &[
    "on_session_start",
    "on_before_tool",
    "on_after_tool",
    "on_turn_end",
];

/// Tool names owned by the core harness; an extension may not shadow them.
const RESERVED_TOOL_NAMES: &[&str] = &[
    "read",
    "write",
    "edit",
    "grep",
    "find",
    "bash",
    "bg_list",
    "bg_logs",
    "bg_send_input",
    "bg_kill",
    "web_search",
    "web_extract",
    "literature",
    "experiments",
    "capability_search",
    "plan",
    "ask_question",
    "task",
    "projects",
    "memory",
    "session_search",
    "show_markdown",
];

// ---------------------------------------------------------------------------
// Manifest schema
// ---------------------------------------------------------------------------

/// One hook entry: either a single argv array or a list of argv arrays.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
enum HookSpec {
    One(Vec<String>),
    Many(Vec<Vec<String>>),
}

impl HookSpec {
    fn into_argvs(self) -> Vec<Vec<String>> {
        match self {
            HookSpec::One(argv) => vec![argv],
            HookSpec::Many(list) => list,
        }
    }
}

/// A tool declared by a manifest.
#[derive(Debug, Clone, Deserialize)]
struct ManifestTool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Option<Value>,
    command: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
    #[serde(default)]
    read_only: bool,
}

/// A custom slash command declared by a manifest.
#[derive(Debug, Clone, Deserialize)]
struct ManifestCommand {
    name: String,
    #[serde(default)]
    description: String,
    command: Vec<String>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

/// `extension.json` document.
#[derive(Debug, Clone, Deserialize)]
struct Manifest {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    tools: Vec<ManifestTool>,
    #[serde(default)]
    hooks: std::collections::BTreeMap<String, HookSpec>,
    #[serde(default)]
    commands: Vec<ManifestCommand>,
}

// ---------------------------------------------------------------------------
// Public descriptors
// ---------------------------------------------------------------------------

/// Summary of one loaded extension (for `/extensions` and RPC listings).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub name: String,
    pub version: String,
    pub description: String,
    /// Directory containing `extension.json`.
    pub path: PathBuf,
    /// Names of the tools the extension registers.
    pub tools: Vec<String>,
    /// Hook names this extension participates in (sorted).
    pub hooks: Vec<String>,
    /// Names of the custom slash commands.
    pub commands: Vec<String>,
}

/// A custom slash command backed by an argv command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionCommand {
    /// Owning extension name.
    pub extension: String,
    /// Command name (without the `ext:` prefix).
    pub name: String,
    pub description: String,
    /// argv of the command (`[0]` is the program).
    pub argv: Vec<String>,
    /// Per-command timeout override in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl ExtensionCommand {
    /// `name` with the owning extension as namespace.
    pub fn qualified_name(&self) -> String {
        format!("{}:{}", self.extension, self.name)
    }
}

/// Result of one hook script invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookOutcome {
    /// Extension that owns the hook.
    pub extension: String,
    /// Hook name (`on_session_start`, ...).
    pub hook: String,
    /// False when the script exited non-zero, timed out or failed to start.
    pub ok: bool,
    /// Captured stdout, truncated to [`MAX_HOOK_OUTPUT_CHARS`].
    pub output: String,
    /// Failure detail when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

// ---------------------------------------------------------------------------
// Internal records
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct HookScript {
    argv: Vec<String>,
    timeout_ms: Option<u64>,
}

#[derive(Debug, Clone)]
struct LoadedExtension {
    info: ExtensionInfo,
    dir: PathBuf,
    tools: Vec<ManifestTool>,
    hooks: BTreeMap<String, Vec<HookScript>>,
    commands: Vec<ExtensionCommand>,
}

/// Loaded extension registry, ready to hand tools to a [`porcupine_tools::ToolRegistry`]
/// and to fire lifecycle hooks.
#[derive(Debug, Clone, Default)]
pub struct ExtensionManager {
    extensions: Vec<LoadedExtension>,
    errors: Vec<String>,
    /// True when loading was skipped because `cfg.extensions.enabled` is false.
    disabled: bool,
    /// Global hook timeout override from `cfg.extensions.hook_timeout_ms`.
    hook_timeout_ms: Option<u64>,
    /// Workspace the manager was loaded for (sent in hook/command payloads).
    cwd: PathBuf,
}

impl ExtensionManager {
    /// An empty, disabled manager (used when extensions are switched off).
    pub fn disabled() -> Self {
        Self {
            disabled: true,
            ..Self::default()
        }
    }

    /// Load every extension visible from `cfg`, `home_dir` and `cwd`.
    ///
    /// Returns an empty (disabled) manager when `cfg.extensions.enabled` is
    /// false. Never panics: broken manifests land in [`Self::errors`].
    pub fn load_all(cfg: &Config, home_dir: &Path, cwd: &Path) -> Self {
        let mut manager = Self {
            extensions: Vec::new(),
            errors: Vec::new(),
            disabled: !cfg.extensions.enabled,
            hook_timeout_ms: cfg.extensions.hook_timeout_ms,
            cwd: cwd.to_path_buf(),
        };
        if !cfg.extensions.enabled {
            return manager;
        }

        let mut candidates: Vec<PathBuf> = Vec::new();
        // 1. User-installed extensions.
        candidates.extend(scan_extension_dir(&home_dir.join("extensions")));
        // 2. Configured extra directories.
        for raw in &cfg.extensions.dirs {
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let dir = expand_dir(raw, home_dir, cwd);
            candidates.extend(scan_extension_dir(&dir));
        }
        // 3. Project-local extensions, only when the workspace is trusted.
        if is_workspace_trusted(cfg, cwd) {
            candidates.extend(scan_extension_dir(&cwd.join(WORKSPACE_EXTENSIONS_DIR)));
        }

        // Deterministic order plus de-duplication of identical manifest paths.
        candidates.sort();
        candidates.dedup();

        let mut seen_names: BTreeSet<String> = BTreeSet::new();
        let mut seen_tools: BTreeSet<String> =
            RESERVED_TOOL_NAMES.iter().map(|s| s.to_string()).collect();
        // Commands are stored per extension and resolved at call time, so a
        // bare-name collision is recorded as an error while both commands stay
        // reachable through their `ext:name` form.
        let mut declared_commands: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for manifest_path in candidates {
            match load_manifest(&manifest_path) {
                Ok((manifest, dir)) => {
                    let name = manifest.name.trim().to_string();
                    if !is_valid_extension_name(&name) {
                        manager.errors.push(format!(
                            "{}: invalid extension name `{}` (expected [a-z0-9][a-z0-9_-]*)",
                            manifest_path.display(),
                            manifest.name
                        ));
                        continue;
                    }
                    if !seen_names.insert(name.clone()) {
                        manager.errors.push(format!(
                            "{}: duplicate extension `{}` (already loaded, skipped)",
                            manifest_path.display(),
                            name
                        ));
                        continue;
                    }
                    let ext = build_extension(
                        name,
                        &manifest_path,
                        &dir,
                        manifest,
                        &mut seen_tools,
                        &mut declared_commands,
                        &mut manager.errors,
                    );
                    manager.extensions.push(ext);
                }
                Err(err) => manager.errors.push(err),
            }
        }

        manager
            .extensions
            .sort_by(|a, b| a.info.name.cmp(&b.info.name));
        manager
    }

    /// True when no extension was loaded.
    pub fn is_empty(&self) -> bool {
        self.extensions.is_empty()
    }

    /// True when loading was skipped because extensions are disabled.
    pub fn is_disabled(&self) -> bool {
        self.disabled
    }

    /// Problems encountered while discovering/parsing manifests, in load order.
    pub fn errors(&self) -> Vec<String> {
        self.errors.clone()
    }

    /// Summary of every loaded extension, sorted by name.
    pub fn list(&self) -> Vec<ExtensionInfo> {
        self.extensions.iter().map(|e| e.info.clone()).collect()
    }

    /// Every custom slash command, in extension order.
    pub fn commands(&self) -> Vec<ExtensionCommand> {
        self.extensions
            .iter()
            .flat_map(|e| e.commands.iter().cloned())
            .collect()
    }

    /// Every tool provided by every loaded extension.
    pub fn tools(&self) -> Vec<Arc<dyn ToolTrait>> {
        let mut out: Vec<Arc<dyn ToolTrait>> = Vec::new();
        for ext in &self.extensions {
            for tool in &ext.tools {
                out.push(Arc::new(ExtensionTool::new(
                    ext.info.name.clone(),
                    ext.dir.clone(),
                    tool.clone(),
                    self.hook_timeout_ms,
                )));
            }
        }
        out
    }

    /// Register every extension tool in `registry`.
    ///
    /// Core tool names are never replaced: a manifest tool whose name collides
    /// with an existing registration is skipped (it was already rejected at
    /// load time when it collided with a reserved core name).
    pub fn register_tools_into(&self, registry: &mut porcupine_tools::ToolRegistry) {
        for tool in self.tools() {
            let name = tool.definition().name;
            if registry.contains(&name) {
                continue;
            }
            registry.register(tool);
        }
    }

    /// Run `hook` for every extension that declares it.
    ///
    /// `context` is merged into the JSON payload sent on stdin; it wins over
    /// the manager-provided `hook`/`cwd` keys on collision. Extensions are
    /// visited in load order (sorted by name), and their scripts in manifest
    /// order.
    pub async fn run_hook(&self, hook: &str, context: &Value) -> Vec<HookOutcome> {
        let mut outcomes = Vec::new();
        for ext in &self.extensions {
            let Some(scripts) = ext.hooks.get(hook) else {
                continue;
            };
            let mut payload = Map::new();
            payload.insert("hook".to_string(), Value::String(hook.to_string()));
            payload.insert(
                "cwd".to_string(),
                Value::String(self.cwd.to_string_lossy().to_string()),
            );
            if let Value::Object(ctx) = context {
                for (k, v) in ctx {
                    payload.insert(k.clone(), v.clone());
                }
            }
            let payload = Value::Object(payload);
            let stdin_text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());

            for script in scripts {
                let timeout = resolve_timeout(script.timeout_ms, self.hook_timeout_ms);
                let outcome = run_script(
                    &ext.info.name,
                    hook,
                    &script.argv,
                    &ext.dir,
                    &stdin_text,
                    timeout,
                    MAX_HOOK_OUTPUT_CHARS,
                )
                .await;
                outcomes.push(outcome);
            }
        }
        outcomes
    }

    /// Run a custom slash command. `name` is either the bare command name or
    /// `ext:name`. When several extensions declare the same bare name the
    /// first (lexicographically by extension name) wins.
    pub async fn run_command(&self, name: &str, args: &str) -> Result<String> {
        let target = name.trim();
        if target.is_empty() {
            return Err(PorcupineError::tool_args(
                "extension_command",
                "empty command name",
            ));
        }
        let (wanted_ext, wanted_name) = match target.split_once(':') {
            Some((ext, cmd)) if !ext.is_empty() && !cmd.is_empty() => (Some(ext), cmd),
            _ => (None, target),
        };
        let found = self.commands().into_iter().find(|cmd| {
            let name_matches = cmd.name == wanted_name;
            match wanted_ext {
                Some(ext) => name_matches && cmd.extension == ext,
                None => name_matches,
            }
        });
        let Some(cmd) = found else {
            return Err(PorcupineError::tool_args(
                "extension_command",
                format!("no extension command named `{target}`"),
            ));
        };
        let dir = self
            .extensions
            .iter()
            .find(|e| e.info.name == cmd.extension)
            .map(|e| e.dir.clone())
            .unwrap_or_else(|| PathBuf::from("."));
        let payload = json!({
            "command": cmd.name,
            "args": args,
            "cwd": self.cwd.to_string_lossy().to_string(),
            "extension": cmd.extension,
        });
        let stdin_text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".to_string());
        let timeout = resolve_timeout(cmd.timeout_ms, self.hook_timeout_ms);
        let outcome = run_script(
            &cmd.extension,
            &cmd.name,
            &cmd.argv,
            &dir,
            &stdin_text,
            timeout,
            MAX_TOOL_OUTPUT_CHARS,
        )
        .await;
        if outcome.ok {
            Ok(outcome.output)
        } else {
            Err(PorcupineError::Io(format!(
                "extension command `{}` failed: {}",
                cmd.qualified_name(),
                outcome.error.unwrap_or_else(|| "unknown error".to_string())
            )))
        }
    }

    /// Look up one extension summary by name.
    pub fn get(&self, name: &str) -> Option<ExtensionInfo> {
        self.extensions
            .iter()
            .find(|e| e.info.name == name)
            .map(|e| e.info.clone())
    }
}

/// A manifest tool exposed as a [`ToolTrait`].
#[derive(Debug, Clone)]
pub struct ExtensionTool {
    extension: String,
    dir: PathBuf,
    tool: ManifestTool,
    hook_timeout_ms: Option<u64>,
}

impl ExtensionTool {
    fn new(
        extension: String,
        dir: PathBuf,
        tool: ManifestTool,
        hook_timeout_ms: Option<u64>,
    ) -> Self {
        Self {
            extension,
            dir,
            tool,
            hook_timeout_ms,
        }
    }

    /// Owning extension name.
    pub fn extension(&self) -> &str {
        &self.extension
    }

    /// Manifest tool name.
    pub fn tool_name(&self) -> &str {
        &self.tool.name
    }

    /// argv executed for a tool call.
    pub fn argv(&self) -> &[String] {
        &self.tool.command
    }

    fn timeout(&self) -> Duration {
        let ms = self
            .tool
            .timeout_ms
            .or(self.hook_timeout_ms)
            .unwrap_or(DEFAULT_TIMEOUT_MS);
        Duration::from_millis(ms.max(1))
    }
}

#[async_trait]
impl ToolTrait for ExtensionTool {
    fn definition(&self) -> ToolDefinition {
        let parameters = self
            .tool
            .parameters
            .clone()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({ "type": "object" }));
        ToolDefinition {
            name: self.tool.name.clone(),
            description: self.tool.description.clone(),
            parameters,
            risk: if self.tool.read_only {
                ToolRisk::ReadOnly
            } else {
                ToolRisk::Mutating
            },
            category: format!("extension:{}", self.extension),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let payload = json!({
            "tool": self.tool.name,
            "arguments": args,
        });
        let stdin_text = match serde_json::to_string(&payload) {
            Ok(text) => text,
            Err(err) => {
                return Ok(ToolOutput::error(format!(
                    "extension tool `{}` could not serialize arguments: {err}",
                    self.tool.name
                )))
            }
        };
        let timeout = self.timeout();
        let started = std::time::Instant::now();
        let outcome = run_script(
            &self.extension,
            &self.tool.name,
            &self.tool.command,
            &self.dir,
            &stdin_text,
            timeout,
            MAX_TOOL_OUTPUT_CHARS,
        )
        .await;
        let base = json!({
            "extension": self.extension,
            "tool": self.tool.name,
            "session_id": ctx.session_id,
        });
        if !outcome.ok {
            let detail = outcome
                .error
                .unwrap_or_else(|| "extension tool failed".to_string());
            let mut content = format!("extension tool `{}` failed: {detail}", self.tool.name);
            if !outcome.output.trim().is_empty() {
                content.push('\n');
                content.push_str(outcome.output.trim_end());
            }
            return Ok(ToolOutput::error(content).with_metadata(base));
        }
        let (content, is_error) = parse_tool_stdout(&outcome.output);
        let mut metadata = base;
        if let Some(obj) = metadata.as_object_mut() {
            obj.insert("timed_out".to_string(), Value::Bool(false));
            obj.insert(
                "duration_ms".to_string(),
                json!(started.elapsed().as_millis() as u64),
            );
        }
        let out = if is_error {
            ToolOutput::error(content)
        } else {
            ToolOutput::ok(content)
        };
        Ok(out.with_metadata(metadata))
    }
}

/// Interpret a tool's stdout: either the JSON envelope
/// `{"output": "...", "is_error": bool}` or plain text.
fn parse_tool_stdout(stdout: &str) -> (String, bool) {
    let trimmed = stdout.trim();
    if trimmed.starts_with('{') {
        if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
            let has_envelope_key = map.contains_key("output") || map.contains_key("is_error");
            if has_envelope_key {
                let is_error = map
                    .get("is_error")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let output = match map.get("output") {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                };
                return (output, is_error);
            }
        }
    }
    (stdout.trim_end().to_string(), false)
}

// ---------------------------------------------------------------------------
// Loading helpers
// ---------------------------------------------------------------------------

/// Candidate manifest paths inside `dir`: `<dir>/extension.json` plus
/// `<dir>/*/extension.json`, sorted.
fn scan_extension_dir(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if !dir.is_dir() {
        return out;
    }
    let direct = dir.join(MANIFEST_FILE);
    if direct.is_file() {
        out.push(direct);
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    subdirs.sort();
    for sub in subdirs {
        let manifest = sub.join(MANIFEST_FILE);
        if manifest.is_file() {
            out.push(manifest);
        }
    }
    out.sort();
    out
}

/// Resolve a configured extension directory: `~/x` expands against `$HOME`,
/// absolute paths are used verbatim, relative paths are tried against `cwd`
/// first and then `home_dir`.
fn expand_dir(raw: &str, home_dir: &Path, cwd: &Path) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    let path = PathBuf::from(raw);
    if path.is_absolute() {
        return path;
    }
    let from_cwd = cwd.join(&path);
    if from_cwd.exists() {
        return from_cwd;
    }
    let from_home = home_dir.join(&path);
    if from_home.exists() {
        from_home
    } else {
        from_cwd
    }
}

fn load_manifest(path: &Path) -> std::result::Result<(Manifest, PathBuf), String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("{}: unreadable manifest: {e}", path.display()))?;
    let manifest: Manifest = serde_json::from_str(&raw)
        .map_err(|e| format!("{}: invalid manifest JSON: {e}", path.display()))?;
    let dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));
    Ok((manifest, dir))
}

fn build_extension(
    name: String,
    manifest_path: &Path,
    dir: &Path,
    manifest: Manifest,
    seen_tools: &mut BTreeSet<String>,
    seen_command_names: &mut BTreeMap<String, Vec<String>>,
    errors: &mut Vec<String>,
) -> LoadedExtension {
    let mut tools_out: Vec<ManifestTool> = Vec::new();
    let mut tool_names: Vec<String> = Vec::new();
    for mut tool in manifest.tools {
        let tool_name = tool.name.trim().to_string();
        if !is_valid_tool_name(&tool_name) {
            errors.push(format!(
                "{}: extension `{name}` declares invalid tool name `{}` (expected [a-z][a-z0-9_]*)",
                manifest_path.display(),
                tool.name
            ));
            continue;
        }
        if tool.command.is_empty() || tool.command[0].trim().is_empty() {
            errors.push(format!(
                "{}: extension `{name}` tool `{tool_name}` has an empty command",
                manifest_path.display()
            ));
            continue;
        }
        if !seen_tools.insert(tool_name.clone()) {
            errors.push(format!(
                "{}: extension `{name}` tool `{tool_name}` collides with an already registered tool (skipped)",
                manifest_path.display()
            ));
            continue;
        }
        if tool.description.trim().is_empty() {
            tool.description = format!("Tool `{tool_name}` provided by extension `{name}`.");
        }
        tool.name = tool_name.clone();
        tool_names.push(tool_name);
        tools_out.push(tool);
    }

    let mut hooks_out: BTreeMap<String, Vec<HookScript>> = BTreeMap::new();
    for (hook_name, spec) in manifest.hooks {
        let hook_name = hook_name.trim().to_string();
        if hook_name.is_empty() {
            continue;
        }
        let mut scripts = Vec::new();
        for argv in spec.into_argvs() {
            if argv.is_empty() || argv[0].trim().is_empty() {
                errors.push(format!(
                    "{}: extension `{name}` hook `{hook_name}` has an empty command",
                    manifest_path.display()
                ));
                continue;
            }
            scripts.push(HookScript {
                argv,
                timeout_ms: None,
            });
        }
        if scripts.is_empty() {
            continue;
        }
        if !KNOWN_HOOKS.contains(&hook_name.as_str()) {
            errors.push(format!(
                "{}: extension `{name}` declares unknown hook `{hook_name}` (kept, the runtime will only fire it if requested)",
                manifest_path.display()
            ));
        }
        hooks_out.entry(hook_name).or_default().extend(scripts);
    }

    let mut commands_out: Vec<ExtensionCommand> = Vec::new();
    let mut command_names: Vec<String> = Vec::new();
    for cmd in manifest.commands {
        let cmd_name = cmd.name.trim().to_string();
        if cmd_name.is_empty() {
            errors.push(format!(
                "{}: extension `{name}` declares a command without a name",
                manifest_path.display()
            ));
            continue;
        }
        if cmd.command.is_empty() || cmd.command[0].trim().is_empty() {
            errors.push(format!(
                "{}: extension `{name}` command `{cmd_name}` has an empty command",
                manifest_path.display()
            ));
            continue;
        }
        if let Some(owners) = seen_command_names.get_mut(&cmd_name) {
            if owners.len() == 1 {
                errors.push(format!(
                    "{}: extension `{name}` command `{cmd_name}` shadows the command from `{}` (bare `/{cmd_name}` resolves to the first extension by name; use `{}:{cmd_name}` to reach this one)",
                    manifest_path.display(),
                    owners[0],
                    name
                ));
            }
            if !owners.contains(&name) {
                owners.push(name.clone());
            }
        } else {
            seen_command_names.insert(cmd_name.clone(), vec![name.clone()]);
        }
        command_names.push(cmd_name.clone());
        commands_out.push(ExtensionCommand {
            extension: name.clone(),
            name: cmd_name,
            description: cmd.description,
            argv: cmd.command,
            timeout_ms: cmd.timeout_ms,
        });
    }

    let info = ExtensionInfo {
        name: name.clone(),
        version: manifest.version,
        description: manifest.description,
        path: dir.to_path_buf(),
        tools: tool_names,
        hooks: hooks_out.keys().cloned().collect(),
        commands: command_names,
    };

    LoadedExtension {
        info,
        dir: dir.to_path_buf(),
        tools: tools_out,
        hooks: hooks_out,
        commands: commands_out,
    }
}

/// `[a-z][a-z0-9_]*`.
pub fn is_valid_tool_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_lowercase() {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Extension names: `[a-z0-9][a-z0-9_-]*`, at most 64 characters.
pub fn is_valid_extension_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-')
}

fn resolve_timeout(per_command: Option<u64>, global: Option<u64>) -> Duration {
    let ms = per_command.or(global).unwrap_or(DEFAULT_TIMEOUT_MS);
    Duration::from_millis(ms.max(1))
}

// ---------------------------------------------------------------------------
// Process execution
// ---------------------------------------------------------------------------

struct ScriptRun {
    ok: bool,
    output: String,
    error: Option<String>,
}

/// Execute one argv script with a JSON stdin payload, bounded by `timeout`.
///
/// On timeout the child is killed and the run is reported as failed. Never
/// panics and never blocks past the timeout.
async fn run_script(
    extension: &str,
    label: &str,
    argv: &[String],
    dir: &Path,
    stdin_text: &str,
    timeout: Duration,
    max_output_chars: usize,
) -> HookOutcome {
    let run = execute_argv(argv, dir, extension, stdin_text, timeout, max_output_chars).await;
    HookOutcome {
        extension: extension.to_string(),
        hook: label.to_string(),
        ok: run.ok,
        output: run.output,
        error: run.error,
    }
}

async fn execute_argv(
    argv: &[String],
    dir: &Path,
    extension: &str,
    stdin_text: &str,
    timeout: Duration,
    max_output_chars: usize,
) -> ScriptRun {
    let Some((program, args)) = argv.split_first() else {
        return ScriptRun {
            ok: false,
            output: String::new(),
            error: Some("empty command argv".to_string()),
        };
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .env("PORCUPINE_EXTENSION", extension)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ScriptRun {
                ok: false,
                output: String::new(),
                error: Some(format!("failed to start `{}`: {err}", argv.join(" "))),
            }
        }
    };

    // Feed stdin then close it so the child sees EOF.
    if let Some(mut stdin) = child.stdin.take() {
        let payload = stdin_text.to_string();
        let writer = async move {
            let _ = stdin.write_all(payload.as_bytes()).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        // Write in the background so a child that never reads stdin cannot
        // deadlock the timeout path.
        tokio::spawn(writer);
    }

    let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => output,
        Ok(Err(err)) => {
            return ScriptRun {
                ok: false,
                output: String::new(),
                error: Some(format!("failed to run `{}`: {err}", argv.join(" "))),
            }
        }
        Err(_) => {
            // `wait_with_output` consumed the child; the kill-on-drop guard in
            // the future tears the process down when the future is dropped.
            return ScriptRun {
                ok: false,
                output: String::new(),
                error: Some(format!(
                    "timed out after {} ms: {}",
                    timeout.as_millis(),
                    argv.join(" ")
                )),
            };
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    let stdout = truncate_chars(&stdout, max_output_chars);
    if output.status.success() {
        ScriptRun {
            ok: true,
            output: stdout,
            error: None,
        }
    } else {
        let code = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let detail = stderr.trim();
        let mut error = format!("exit status {code}");
        if !detail.is_empty() {
            error.push_str(": ");
            error.push_str(&truncate_chars(detail, 2048));
        }
        ScriptRun {
            ok: false,
            output: stdout,
            error: Some(error),
        }
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("\n…[truncated]");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_tool_and_extension_names() {
        assert!(is_valid_tool_name("my_tool"));
        assert!(is_valid_tool_name("a1"));
        assert!(!is_valid_tool_name("MyTool"));
        assert!(!is_valid_tool_name("1tool"));
        assert!(!is_valid_tool_name("my-tool"));
        assert!(!is_valid_tool_name(""));

        assert!(is_valid_extension_name("my-ext"));
        assert!(is_valid_extension_name("ext_1"));
        assert!(!is_valid_extension_name("-bad"));
        assert!(!is_valid_extension_name("../evil"));
        assert!(!is_valid_extension_name("has space"));
    }

    #[test]
    fn parses_tool_stdout_envelope_and_plain_text() {
        assert_eq!(
            parse_tool_stdout("{\"output\":\"hi\",\"is_error\":false}"),
            ("hi".to_string(), false)
        );
        assert_eq!(
            parse_tool_stdout("{\"output\":\"bad\",\"is_error\":true}"),
            ("bad".to_string(), true)
        );
        assert_eq!(
            parse_tool_stdout("plain text\n"),
            ("plain text".to_string(), false)
        );
        assert_eq!(
            parse_tool_stdout("{\"unrelated\":1}"),
            ("{\"unrelated\":1}".to_string(), false)
        );
    }

    #[test]
    fn truncate_marks_cut_text() {
        let s = truncate_chars(&"a".repeat(20), 5);
        assert!(s.starts_with("aaaaa"));
        assert!(s.contains("truncated"));
        assert_eq!(truncate_chars("abc", 10), "abc");
    }

    #[test]
    fn disabled_manager_has_no_extensions() {
        let m = ExtensionManager::disabled();
        assert!(m.is_empty());
        assert!(m.is_disabled());
        assert!(m.errors().is_empty());
        assert!(m.list().is_empty());
        assert!(m.tools().is_empty());
    }
}
