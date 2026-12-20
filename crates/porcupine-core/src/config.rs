use crate::model::ThinkingLevel;
use crate::{PorcupineError, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Approval policy for tools/commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionMode {
    /// Confirm every bash command and file mutation.
    Ask,
    /// Safe operations run; flagged operations are confirmed.
    #[default]
    Normal,
    /// Safe operations run; flagged operations go through the safety gate.
    Auto,
}

impl InteractionMode {
    pub fn label(&self) -> &'static str {
        match self {
            InteractionMode::Ask => "ASK",
            InteractionMode::Normal => "NORMAL",
            InteractionMode::Auto => "AUTO",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ask" => Some(InteractionMode::Ask),
            "normal" => Some(InteractionMode::Normal),
            "auto" => Some(InteractionMode::Auto),
            _ => None,
        }
    }

    pub fn cycle(&self) -> Self {
        match self {
            InteractionMode::Ask => InteractionMode::Normal,
            InteractionMode::Normal => InteractionMode::Auto,
            InteractionMode::Auto => InteractionMode::Ask,
        }
    }
}

impl std::fmt::Display for InteractionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Right-hand HUD layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HudMode {
    /// Full-height right cockpit panel when width >= 104.
    #[default]
    Cockpit,
    /// No right panel; plan/subagent chips live in the footer.
    Compact,
    /// No right panel, minimal footer, no chips.
    Minimal,
}

impl HudMode {
    pub fn label(&self) -> &'static str {
        match self {
            HudMode::Cockpit => "cockpit",
            HudMode::Compact => "compact",
            HudMode::Minimal => "minimal",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cockpit" | "full" => Some(HudMode::Cockpit),
            "compact" => Some(HudMode::Compact),
            "minimal" | "min" => Some(HudMode::Minimal),
            _ => None,
        }
    }

    pub fn cycle(&self) -> Self {
        match self {
            HudMode::Cockpit => HudMode::Compact,
            HudMode::Compact => HudMode::Minimal,
            HudMode::Minimal => HudMode::Cockpit,
        }
    }
}

impl std::fmt::Display for HudMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

/// Runtime configuration persisted as `$PORCUPINE_RS_HOME/settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Root state directory (`~/.porcupine-rs` or `$PORCUPINE_RS_HOME`).
    pub home_dir: PathBuf,
    /// Working directory for tools.
    pub cwd: PathBuf,
    pub default_provider: Option<String>,
    pub default_model: Option<String>,
    /// Optional base URL override applied to the resolved model.
    pub base_url: Option<String>,
    pub thinking_level: ThinkingLevel,
    pub mode: InteractionMode,
    pub hud_mode: HudMode,
    /// Disable session persistence for this run.
    pub no_session: bool,
    /// Extra system prompt appended after the built-in prompt.
    pub system_prompt: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f32>,
    pub subagent_concurrency: usize,
    /// Optional model override for subagents (`"provider/model"`). `None` inherits the active model.
    #[serde(default)]
    pub subagent_model: Option<String>,
    /// Optional default reasoning/thinking override for subagents (`None` = inherit Main Agent).
    #[serde(default)]
    pub subagent_thinking: Option<ThinkingLevel>,
    /// Maximum agent tool-loop iterations per turn.
    pub max_agent_steps: usize,
    /// Optional directory containing provider catalog JSON files.
    pub model_catalog_dir: Option<PathBuf>,
    pub request_timeout_secs: u64,
    pub max_retries: u32,
    pub server_port: u16,
    /// Fraction of context window at which auto-compaction kicks in (default 0.85 = 85%).
    pub auto_compact_threshold: f32,
    /// Optional hard token ceiling for auto-compaction on huge (e.g. 1M) context windows
    /// (default 100_000; set to 0 to use pure `auto_compact_threshold * context_window`).
    #[serde(default = "default_auto_compact_max_tokens")]
    pub auto_compact_max_tokens: u64,
    /// Defer MCP and specialized built-in tool schemas behind `capability_search` + `invoke_tool`
    /// so `tools[]` stays small (~14 core tools) and byte-frozen for maximum KV cache hits.
    #[serde(default = "default_true")]
    pub deferred_tools: bool,
    /// Wrap bash commands in an OS sandbox when available.
    pub sandbox: bool,
    /// Persisted `/theme` selection (None → default "ember-neon").
    #[serde(default)]
    pub theme: Option<String>,
    /// Workspace paths explicitly trusted via `/trust`.
    #[serde(default)]
    pub trusted_projects: Vec<String>,
    /// Configured MCP servers, connected at startup when enabled.
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
    /// Whether finalized thinking blocks start collapsed (Ctrl+T expands).
    #[serde(default = "default_true")]
    pub collapse_thinking: bool,
    /// Scoped model filter set via `/scoped-models` (`provider/model` refs).
    /// Empty = every catalog model is selectable.
    #[serde(default)]
    pub scoped_models: Vec<String>,
    /// Runtime extension loader settings.
    #[serde(default)]
    pub extensions: ExtensionsConfig,
    /// Ecosystem bridges settings (Discord, Telegram, iMessage, Email, X, Voice).
    #[serde(default)]
    pub bridges: BridgesConfig,
    /// When true the runtime resolves a per-turn thinking level dynamically
    /// from the prompt via adaptive reasoning instead of the fixed level.
    #[serde(default)]
    pub adaptive_thinking: bool,
    /// Named subagent profiles (`@explore`, `@architect`, `@reviewer`, ...).
    #[serde(default)]
    pub profiles: Vec<AgentProfile>,
    /// LSP client settings.
    #[serde(default)]
    pub lsp: LspConfig,
    /// Enable shadow-git workspace snapshots (`/undo`, `/redo`, `/diff`).
    #[serde(default = "default_true")]
    pub snapshots_enabled: bool,
    /// JARVIS-style proactive heartbeat & scheduled-task delivery to Discord.
    #[serde(default)]
    pub proactivity: ProactivityConfig,
}

/// Configuration for the proactive heartbeat engine (`/proactive`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProactivityConfig {
    /// Master switch toggled via `/proactive on` / `/proactive off`.
    #[serde(default)]
    pub enabled: bool,
    /// Minutes between autonomous heartbeat checks (default: 15, min: 1).
    #[serde(default = "default_proactivity_interval")]
    pub interval_mins: u64,
    /// Target bridge name (default: `"discord"`).
    #[serde(default = "default_proactivity_bridge")]
    pub bridge: String,
    /// Destination Discord channel id (set via `/proactive channel <id>`).
    #[serde(default)]
    pub channel_id: Option<String>,
    /// Automatically send completed `/cron`, `/remind`, and `/task` outputs to the channel.
    #[serde(default = "default_true")]
    pub deliver_tasks: bool,
    /// Deduplication cooldown in minutes for identical proactive alerts (default: 60).
    #[serde(default = "default_proactivity_cooldown")]
    pub cooldown_mins: u64,
}

fn default_proactivity_interval() -> u64 {
    15
}

fn default_proactivity_bridge() -> String {
    "discord".to_string()
}

fn default_proactivity_cooldown() -> u64 {
    60
}

impl Default for ProactivityConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            interval_mins: default_proactivity_interval(),
            bridge: default_proactivity_bridge(),
            channel_id: None,
            deliver_tasks: true,
            cooldown_mins: default_proactivity_cooldown(),
        }
    }
}

/// A named agent profile for scoped subagents (built-in `@explore`, `@architect`,
/// `@reviewer` plus user-defined profiles from `settings.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct AgentProfile {
    /// Profile name without the leading `@` (e.g. `explore`).
    pub name: String,
    /// One-line description shown in pickers/help.
    #[serde(default)]
    pub description: String,
    /// Optional model override (`provider/model` or a bare model id).
    #[serde(default)]
    pub model: Option<String>,
    /// Optional thinking level override.
    #[serde(default)]
    pub thinking: Option<ThinkingLevel>,
    /// Read-only profile: mutating tools are filtered out.
    #[serde(default)]
    pub read_only: bool,
    /// Explicit allowed tool names (empty = all tools minus mutating when
    /// `read_only`).
    #[serde(default)]
    pub allowed_tools: Vec<String>,
    /// Extra system prompt appended for this profile.
    #[serde(default)]
    pub system_prompt: Option<String>,
}

/// Native LSP client settings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LspConfig {
    /// Master switch for the LSP client.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// How long a post-edit diagnostics wait may block (milliseconds).
    #[serde(default = "default_lsp_timeout")]
    pub diagnostic_timeout_ms: u64,
    /// Optional per-language server overrides (`"rs" -> ["rust-analyzer"]`).
    #[serde(default)]
    pub servers: std::collections::BTreeMap<String, Vec<String>>,
}

fn default_lsp_timeout() -> u64 {
    800
}

impl Default for LspConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            diagnostic_timeout_ms: default_lsp_timeout(),
            servers: std::collections::BTreeMap::new(),
        }
    }
}

/// Runtime extension loader settings (persisted in `settings.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ExtensionsConfig {
    /// Master switch for loading extensions.
    #[serde(default)]
    pub enabled: bool,
    /// Extra extension directories (each holds `*/extension.json`).
    #[serde(default)]
    pub dirs: Vec<String>,
    /// Per-hook timeout in milliseconds (None -> 30 s default).
    #[serde(default)]
    pub hook_timeout_ms: Option<u64>,
}

/// One external bridge endpoint configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BridgeConfig {
    /// Enable this bridge.
    #[serde(default)]
    pub enabled: bool,
    /// Environment variable holding the primary secret/token.
    #[serde(default)]
    pub token_env: Option<String>,
    /// Literal token (discouraged; env preferred).
    #[serde(default)]
    pub token: Option<String>,
    /// Base URL override (API host / mock server).
    #[serde(default)]
    pub base_url: Option<String>,
    /// Allowed chat/channel/sender ids (empty = no allowlist).
    #[serde(default)]
    pub allow: Vec<String>,
    /// Extra adapter options (host/port/voice/model/handle...).
    #[serde(default)]
    pub options: std::collections::BTreeMap<String, String>,
}

/// Ecosystem bridge configuration (all bridges off by default).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BridgesConfig {
    /// Master switch: start polling for configured bridges.
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub discord: BridgeConfig,
    #[serde(default)]
    pub telegram: BridgeConfig,
    #[serde(default)]
    pub imessage: BridgeConfig,
    #[serde(default)]
    pub email: BridgeConfig,
    #[serde(default)]
    pub x: BridgeConfig,
    #[serde(default)]
    pub voice: BridgeConfig,
}

/// One configured MCP server (persisted in `settings.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    pub transport: McpServerTransport,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional allowlist of MCP tool names. Empty = every tool the server exposes.
    #[serde(default)]
    pub allowed_tools: Vec<String>,
}

fn default_true() -> bool {
    true
}

fn default_auto_compact_max_tokens() -> u64 {
    100_000
}

/// Transport for an MCP server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerTransport {
    /// Spawn a child process and speak JSON-RPC over stdio.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::BTreeMap<String, String>,
    },
    /// Connect to a Streamable-HTTP MCP endpoint.
    Http {
        url: String,
        #[serde(default)]
        headers: std::collections::BTreeMap<String, String>,
    },
}

impl Default for Config {
    fn default() -> Self {
        let home_dir = Self::resolve_home_dir();
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        Self {
            home_dir,
            cwd,
            default_provider: None,
            default_model: None,
            base_url: None,
            thinking_level: ThinkingLevel::Medium,
            mode: InteractionMode::Normal,
            hud_mode: HudMode::Cockpit,
            no_session: false,
            system_prompt: None,
            max_tokens: None,
            temperature: None,
            subagent_concurrency: 3,
            subagent_model: None,
            subagent_thinking: None,
            max_agent_steps: 0,
            model_catalog_dir: None,
            request_timeout_secs: 120,
            max_retries: 3,
            server_port: 8787,
            auto_compact_threshold: 0.85,
            auto_compact_max_tokens: default_auto_compact_max_tokens(),
            deferred_tools: true,
            sandbox: false,
            theme: None,
            trusted_projects: Vec::new(),
            mcp_servers: Vec::new(),
            collapse_thinking: true,
            scoped_models: Vec::new(),
            extensions: ExtensionsConfig::default(),
            bridges: BridgesConfig::default(),
            adaptive_thinking: false,
            profiles: Vec::new(),
            lsp: LspConfig::default(),
            snapshots_enabled: true,
            proactivity: ProactivityConfig::default(),
        }
    }
}

impl Config {
    /// `$PORCUPINE_RS_HOME` or `$HOME/.porcupine-rs`.
    pub fn resolve_home_dir() -> PathBuf {
        if let Ok(v) = std::env::var("PORCUPINE_RS_HOME") {
            if !v.trim().is_empty() {
                return PathBuf::from(v);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            if !home.trim().is_empty() {
                return PathBuf::from(home).join(".porcupine-rs");
            }
        }
        PathBuf::from(".porcupine-rs")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.home_dir.join("settings.json")
    }

    pub fn sessions_db_path(&self) -> PathBuf {
        self.home_dir.join("sessions.db")
    }

    pub fn auth_path(&self) -> PathBuf {
        self.home_dir.join("auth.json")
    }

    /// Load `settings.json` from `home_dir` if present, else defaults with that home.
    pub fn load(home_dir: &Path) -> Result<Self> {
        let path = home_dir.join("settings.json");
        let mut cfg = if path.exists() {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| PorcupineError::Config(format!("read {}: {e}", path.display())))?;
            serde_json::from_str::<Config>(&text)
                .map_err(|e| PorcupineError::Config(format!("parse {}: {e}", path.display())))?
        } else {
            Config::default()
        };
        cfg.home_dir = home_dir.to_path_buf();
        Ok(cfg)
    }

    pub fn load_default() -> Result<Self> {
        let home = Self::resolve_home_dir();
        Self::load(&home)
    }

    pub fn save(&self) -> Result<()> {
        std::fs::create_dir_all(&self.home_dir)?;
        let path = self.settings_path();
        let text = serde_json::to_string_pretty(self)?;
        std::fs::write(&path, text)?;
        Ok(())
    }
}
