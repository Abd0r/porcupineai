mod attach;

use chrono::{DateTime, Utc};
use clap::{Parser, Subcommand};
use porcupine_agent::extensions::ExtensionManager;
use porcupine_agent::learning::LearningStore;
use porcupine_agent::profiles;
use porcupine_agent::{AgentConfig, AgentDeps, AgentRuntime, RuntimeTaskRunner};
use porcupine_ai::{AiProvider, ModelCatalog, ProviderConfig};
use porcupine_auth::login_flow::list_provider_statuses_for_home;
use porcupine_auth::providers::oauth_flow_kind;
use porcupine_auth::{
    interactive_login, AuthStore, CredentialResolver, LoginFlow, LoginPrompt, OAuthFlowKind,
};
use porcupine_core::{
    AskQuestionCallback, AskQuestionRequest, Config, ContentBlock, HudMode, InteractionMode,
    Message, Model, PorcupineError, Result, Role, ThinkingLevel, ToolTrait,
};
use porcupine_sandbox::PolicyEngine;
use porcupine_server::bridges::{Bridge, BridgeManager};
use porcupine_server::mcp::McpManager;
use porcupine_server::proactivity::format_task_delivery;
use porcupine_server::{
    serve_http_with, AppState, ProactivityEngine, QuestionBroker, ServerConfig, TickOutcome,
};
use porcupine_storage::snapshot::SnapshotManager;
use porcupine_storage::SessionStore;
use porcupine_tools::ask_question::AskQuestionTool;
use porcupine_tools::fs::{EditTool, WriteTool};
use porcupine_tools::lsp::{lsp_tools, LspManager};
use porcupine_tools::memory::{MemoryStore, MemoryTarget, MemoryTool};
use porcupine_tools::projects::{ProjectsStore, ProjectsTool};
use porcupine_tools::session_search::{
    default_session_file, sync_session_file, SessionSearchTool, StoredSessionSnapshot,
};
use porcupine_tools::show_markdown::ShowMarkdownTool;
use porcupine_tools::stacks;
use porcupine_tools::background::BackgroundTaskStatus;
use porcupine_tools::tasks::{NewTask, TaskSchedule, TaskScheduler, TasksTool};
use porcupine_tools::{
    browser_tools, ComputerUseTool, NotebookReadTool, ToolRegistry, VisualizeTool,
};
use porcupine_tui::{
    spawn_input_reader, LoginMethod, ModelChoice, ProviderChoice, SessionChoice, SettingChange,
    SidebarTask, TreeChoice, TuiApp, TuiIntent, TuiOptions, TuiTerminal,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{broadcast, mpsc};
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug, Clone)]
#[command(
    name = "porcupine-rs",
    version,
    about = "Porcupine Agentic Harness - a safe autonomous AI agent (native Rust)",
    disable_help_subcommand = true
)]
struct Cli {
    /// Headless single-shot: run this prompt, print the final answer, exit.
    #[arg(short = 'p', long = "prompt", value_name = "PROMPT")]
    prompt: Option<String>,

    /// Model id (or provider/model) from the catalog.
    #[arg(long, global = true)]
    model: Option<String>,

    /// Provider id (e.g. anthropic, openai, opencode-go).
    #[arg(long, global = true)]
    provider: Option<String>,

    /// Working directory for tools.
    #[arg(long, global = true)]
    cwd: Option<PathBuf>,

    /// State directory (default: $PORCUPINE_RS_HOME or ~/.porcupine-rs).
    #[arg(long, global = true)]
    home: Option<PathBuf>,

    /// Do not persist sessions.
    #[arg(long, global = true)]
    no_session: bool,

    /// HUD mode: cockpit | compact | minimal.
    #[arg(long, global = true)]
    hud: Option<String>,

    /// Force full-screen alternate-screen cockpit (default on GPU terminals).
    #[arg(long, global = true, conflicts_with = "inline")]
    alt: bool,

    /// Force native main-screen inline scrollback (default on macOS Terminal.app).
    #[arg(long, global = true, conflicts_with = "alt")]
    inline: bool,

    /// TUI color theme (e.g. emerald-cyber, ember-neon, synthwave, tokyo-night).
    #[arg(long, global = true)]
    theme: Option<String>,

    /// Interaction mode: ask | normal | auto.
    #[arg(long, global = true)]
    mode: Option<String>,

    /// Thinking level: off | minimal | low | medium | high | xhigh | max.
    #[arg(long, global = true)]
    thinking: Option<String>,

    /// Run bash commands inside the OS sandbox when available.
    #[arg(long, global = true)]
    sandbox: bool,

    /// Extra system prompt text.
    #[arg(long, global = true)]
    system_prompt: Option<String>,

    /// Max output tokens per model request.
    #[arg(long, global = true)]
    max_tokens: Option<u64>,

    /// Directory with provider catalog JSON files (default: builtin catalog).
    #[arg(long, global = true)]
    catalog_dir: Option<PathBuf>,

    /// Resume/attach to a specific session id.
    #[arg(long, global = true)]
    session: Option<String>,

    /// Continue the most recent saved session instead of starting a fresh chat.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_session: bool,

    /// Server port (serve).
    #[arg(long, global = true)]
    port: Option<u16>,

    /// Server bind address (serve).
    #[arg(long, global = true)]
    bind: Option<String>,

    /// Bearer token required on HTTP/WS endpoints except `/api/health` (serve).
    #[arg(long, global = true)]
    token: Option<String>,

    /// Static Web GUI directory to serve (serve).
    #[arg(long, global = true, alias = "gui-dir")]
    web_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug, Clone)]
enum Command {
    /// Run the HTTP + WebSocket RPC server.
    Serve,
    /// Save an API key interactively for a provider.
    Login {
        /// Provider id (e.g. anthropic, openai, opencode-go).
        provider: String,
    },
    /// List models in the catalog.
    Models {
        /// Optional substring filter.
        query: Option<String>,
    },
    /// Attach the native TUI to a running `porcupine-rs serve` server.
    Attach {
        /// Server base URL (e.g. http://127.0.0.1:8787).
        url: String,
    },
    /// Manage the always-on background daemon (macOS LaunchAgent running `serve`).
    Daemon {
        /// Action: install | uninstall | start | stop | status | logs.
        action: String,
    },
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn detect_git_branch(cwd: &std::path::Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Load config, apply CLI overrides, and resolve the directory layout.
fn prepare_config(cli: &Cli) -> Result<Config> {
    if let Some(home) = &cli.home {
        // Keep every Config::resolve_home_dir() consumer (ToolContext.home_dir,
        // resources, subagent persistence) pointed at the same effective home.
        std::env::set_var("PORCUPINE_RS_HOME", home);
    }
    let home = cli.home.clone().unwrap_or_else(Config::resolve_home_dir);
    std::fs::create_dir_all(&home)
        .map_err(|e| PorcupineError::Config(format!("create {}: {e}", home.display())))?;
    let mut cfg = Config::load(&home)?;
    if let Some(cwd) = &cli.cwd {
        let abs = if cwd.is_absolute() {
            cwd.clone()
        } else {
            std::env::current_dir()?.join(cwd)
        };
        let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
        if !canon.is_dir() {
            return Err(PorcupineError::Config(format!(
                "cwd is not a directory: {}",
                canon.display()
            )));
        }
        cfg.cwd = canon;
    } else if !cfg.cwd.is_dir() {
        cfg.cwd = std::env::current_dir()?;
    }
    if let Some(p) = &cli.provider {
        cfg.default_provider = Some(p.clone());
    }
    if let Some(m) = &cli.model {
        cfg.default_model = Some(m.clone());
    }
    if let Some(h) = &cli.hud {
        cfg.hud_mode = HudMode::parse(h)
            .ok_or_else(|| PorcupineError::Config(format!("invalid --hud value: {h}")))?;
    }
    if let Some(m) = &cli.mode {
        cfg.mode = InteractionMode::parse(m)
            .ok_or_else(|| PorcupineError::Config(format!("invalid --mode value: {m}")))?;
    }
    if let Some(t) = &cli.thinking {
        cfg.thinking_level = ThinkingLevel::parse(t)
            .ok_or_else(|| PorcupineError::Config(format!("invalid --thinking value: {t}")))?;
    }
    if cli.no_session {
        cfg.no_session = true;
    }
    if cli.sandbox {
        cfg.sandbox = true;
    }
    if let Some(sp) = &cli.system_prompt {
        cfg.system_prompt = Some(sp.clone());
    }
    if let Some(mt) = cli.max_tokens {
        cfg.max_tokens = Some(mt);
    }
    if let Some(dir) = &cli.catalog_dir {
        cfg.model_catalog_dir = Some(dir.clone());
    }
    if let Some(port) = cli.port {
        cfg.server_port = port;
    }
    Ok(cfg)
}

fn load_catalog(cfg: &Config) -> Result<ModelCatalog> {
    let cache_dir = cfg.home_dir.join("catalog");
    ModelCatalog::load_with_cache(cfg.model_catalog_dir.as_deref(), Some(&cache_dir))
}

fn missing_credential_error(provider: &str) -> PorcupineError {
    let env = porcupine_auth::env_var_for(provider)
        .map(|v| format!(" or set {v}"))
        .unwrap_or_default();
    PorcupineError::Auth(format!(
        "no credential for provider '{provider}'. Run `porcupine-rs login {provider}`{env}"
    ))
}

async fn missing_model_credential_notice(resolver: &CredentialResolver, provider: &str) -> String {
    if provider.eq_ignore_ascii_case("openai")
        && resolver.resolve("openai-codex").await.is_some()
    {
        return "openai-codex is logged in via ChatGPT OAuth — pick an `openai-codex/...` model (or set OPENAI_API_KEY / run `/login openai <key>` for `openai/...` models)".to_string();
    }
    format!(
        "no credential for provider '{provider}'; use /login {provider} <key> or `porcupine-rs login {provider}`"
    )
}

async fn resolve_model_and_key(
    cfg: &Config,
    catalog: &ModelCatalog,
    resolver: &CredentialResolver,
) -> Result<(Model, Option<String>)> {
    let wanted_provider = cfg.default_provider.as_deref();
    let wanted_model = cfg.default_model.as_deref();

    let mut model = match (wanted_provider, wanted_model) {
        (_, Some(m)) => catalog.find(wanted_provider, m).ok_or_else(|| {
            PorcupineError::Config(format!(
                "model '{m}' not found in catalog{}",
                wanted_provider
                    .map(|p| format!(" for provider '{p}'"))
                    .unwrap_or_default()
            ))
        })?,
        (Some(_), None) => {
            // Provider specified without model: pick first model of that provider with a credential.
            let mut chosen = None;
            for m in catalog.models() {
                if Some(m.provider.as_str()) == wanted_provider {
                    if resolver.resolve(m.provider.as_str()).await.is_some() {
                        chosen = Some(m);
                        break;
                    }
                    if chosen.is_none() {
                        chosen = Some(m);
                    }
                }
            }
            chosen.ok_or_else(|| {
                PorcupineError::Config(format!(
                    "no models available for provider '{}'",
                    wanted_provider.unwrap_or_default()
                ))
            })?
        }
        (None, None) => {
            // Prefer the first catalog model whose provider has a credential.
            let mut chosen = None;
            for m in catalog.models() {
                if resolver.resolve(m.provider.as_str()).await.is_some() {
                    chosen = Some(m);
                    break;
                }
            }
            match chosen.or_else(|| catalog.default_model()) {
                Some(m) => m,
                None => {
                    return Err(PorcupineError::Config(
                        "model catalog is empty; pass --model".to_string(),
                    ))
                }
            }
        }
    };

    if let Some(base) = &cfg.base_url {
        model.base_url = base.clone();
    }

    let provider = model.provider.as_str().to_string();
    let cred = resolver.resolve(&provider).await.map(|c| c.value);
    Ok((model, cred))
}

/// Events a background login flow sends back to the TUI event loop.
enum LoginUiEvent {
    /// Something to show the user (browser URL, device code, status).
    Notice(String),
    /// The flow finished (Ok message or Err reason).
    Done {
        provider: String,
        result: std::result::Result<String, String>,
    },
}

/// Tools kept eagerly in `CompletionRequest.tools[]` when `deferred_tools` is enabled.
/// Everything else (MCP connectors, browser, LSP, literature, experiments, bridges, etc.)
/// is deferred behind `capability_search` + `invoke_tool` to keep `tools[]` small and
/// 100% byte-frozen for prompt caching.
fn is_eager_core_tool(name: &str) -> bool {
    matches!(
        name,
        "read"
            | "write"
            | "edit"
            | "grep"
            | "find"
            | "bash"
            | "bg_list"
            | "bg_logs"
            | "bg_send_input"
            | "bg_kill"
            | "plan"
            | "subagent"
            | "memory"
            | "ask_question"
            | "capability_search"
            | "invoke_tool"
            | "repo_map"
            | "web_search"
            | "web_extract"
    )
}

/// Tool registry with the core tools plus any extra (P2A + MCP) tools registered on top.
fn build_registry(extra_tools: &[Arc<dyn ToolTrait>], deferred_tools: bool) -> ToolRegistry {
    let mut registry = ToolRegistry::core();
    if deferred_tools {
        registry.defer_tool("literature");
        registry.defer_tool("experiments");
    }
    for tool in extra_tools {
        let name = tool.definition().name;
        if deferred_tools && !is_eager_core_tool(&name) {
            registry.register_deferred(tool.clone());
        } else {
            registry.register(tool.clone());
        }
    }
    registry
}

/// A pending interactive question from the `ask_question` tool to the TUI.
struct AskUiEvent {
    id: String,
    request: AskQuestionRequest,
    reply: tokio::sync::oneshot::Sender<String>,
}

/// Bridges `ApprovalCallback` (for `Ask`/`Normal` mode tool confirmations)
/// onto the active interactive `AskQuestionCallback` (TUI modal or Web/Desktop
/// `QuestionBroker`). Fail-closed: cancel/Esc/unknown returns `Deny`.
struct AskBackedApprovalCallback {
    ask: Arc<dyn AskQuestionCallback>,
}

#[async_trait::async_trait]
impl porcupine_core::ApprovalCallback for AskBackedApprovalCallback {
    async fn request_approval(
        &self,
        request: porcupine_core::ApprovalRequest,
    ) -> porcupine_core::ApprovalDecision {
        let mut question = format!("Approve `{}`? — {}", request.tool, request.summary);
        if let Some(cmd) = &request.command {
            let trimmed = cmd.trim();
            if !trimmed.is_empty() && !request.summary.contains(trimmed) {
                let preview: String = trimmed.chars().take(180).collect();
                question.push_str(&format!(" ({preview})"));
            }
        }
        let ask_req = AskQuestionRequest {
            question,
            options: vec![
                "Approve".to_string(),
                "Approve always".to_string(),
                "Deny".to_string(),
            ],
            allow_free_text: false,
        };
        match self.ask.ask(ask_req).await {
            Ok(Some(ans)) => match ans.trim().to_ascii_lowercase().as_str() {
                "approve" | "yes" | "y" => porcupine_core::ApprovalDecision::Approve,
                "approve always" | "always" => porcupine_core::ApprovalDecision::ApproveAlways,
                _ => porcupine_core::ApprovalDecision::Deny,
            },
            _ => porcupine_core::ApprovalDecision::Deny,
        }
    }
}

/// `AskQuestionCallback` that forwards questions into the TUI event loop.
struct TuiAskCallback {
    tx: mpsc::UnboundedSender<AskUiEvent>,
}

#[async_trait::async_trait]
impl AskQuestionCallback for TuiAskCallback {
    async fn ask(&self, request: AskQuestionRequest) -> Result<Option<String>> {
        let id = uuid::Uuid::new_v4().to_string();
        let (reply, rx) = tokio::sync::oneshot::channel();
        if self.tx.send(AskUiEvent { id, request, reply }).is_err() {
            return Ok(None);
        }
        match rx.await {
            Ok(answer) if !answer.trim().is_empty() => Ok(Some(answer)),
            _ => Ok(None),
        }
    }
}

/// `AskQuestionCallback` bridged to WebSocket clients in `serve` mode.
struct BrokerAskCallback {
    broker: Arc<QuestionBroker>,
}

#[async_trait::async_trait]
impl AskQuestionCallback for BrokerAskCallback {
    async fn ask(&self, request: AskQuestionRequest) -> Result<Option<String>> {
        Ok(self
            .broker
            .ask(request.question, request.options, request.allow_free_text)
            .await)
    }
}

/// Combine MCP tools with the built-in tools (memory, projects, tasks,
/// session_search, ask_question, show_markdown, bridge tools, extension tools)
/// for registration into the tool registry.
fn build_extra_tools(
    mcp_tools: Vec<Arc<dyn ToolTrait>>,
    tasks: &Arc<TaskScheduler>,
    ask_callback: Option<Arc<dyn AskQuestionCallback>>,
    bridges: &BridgeManager,
    extensions: &ExtensionManager,
    lsp: &Arc<LspManager>,
) -> Vec<Arc<dyn ToolTrait>> {
    let mut tools = mcp_tools;
    tools.push(Arc::new(MemoryTool::new()));
    tools.push(Arc::new(porcupine_tools::RepoMapTool::new()));
    tools.push(Arc::new(ProjectsTool::new()));
    tools.push(Arc::new(TasksTool::new(tasks.clone())));
    tools.push(Arc::new(SessionSearchTool::new()));
    tools.push(Arc::new(ShowMarkdownTool::new()));
    tools.push(Arc::new(NotebookReadTool::new()));
    tools.push(Arc::new(VisualizeTool::new()));
    tools.push(Arc::new(ComputerUseTool::new()));
    tools.extend(browser_tools());
    let ask = match ask_callback {
        Some(callback) => AskQuestionTool::with_callback(callback),
        None => AskQuestionTool::new(),
    };
    tools.push(Arc::new(ask));
    tools.extend(bridges.tools());
    tools.extend(extensions.tools());
    // LSP-aware edit/write tools replace the core ones (same names) and add
    // the four ReadOnly lsp_* tools.
    tools.push(Arc::new(EditTool::with_lsp(lsp.clone())));
    tools.push(Arc::new(WriteTool::with_lsp(lsp.clone())));
    tools.extend(lsp_tools(lsp.clone()));
    tools
}

/// Copy `text` to the system clipboard (pbcopy on macOS, wl-copy/xclip on Linux).
fn copy_to_clipboard(text: &str) -> std::result::Result<&'static str, String> {
    use std::io::Write;
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
    };
    let mut last_err = String::from("no clipboard tool found");
    for (program, args) in candidates {
        let spawned = std::process::Command::new(program)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                let write_ok = child
                    .stdin
                    .take()
                    .map(|mut stdin| stdin.write_all(text.as_bytes()).is_ok())
                    .unwrap_or(false);
                match child.wait() {
                    Ok(status) if write_ok && status.success() => return Ok(program),
                    Ok(status) => last_err = format!("{program} exited with {status}"),
                    Err(e) => last_err = format!("{program}: {e}"),
                }
            }
            Err(e) => last_err = format!("{program}: {e}"),
        }
    }
    Err(last_err)
}

/// Capture a shadow-git snapshot of the workspace before a mutating turn.
fn capture_turn_snapshot(env: &SessionEnv, label: &str) {
    if let Some(manager) = &env.snapshots {
        if let Err(e) = manager.capture(label) {
            tracing::warn!("snapshot capture failed: {e}");
        }
    }
}

/// Sync the append-only session archive used by the `session_search` tool
/// asynchronously on a background blocking thread (coalesced so concurrent
/// syncs never pile up or stall the 120 FPS TUI event loop).
fn sync_session_archive(env: &SessionEnv) {
    static IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let Some(store) = env.store.clone() else {
        return;
    };
    if IN_FLIGHT.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let path = default_session_file(&env.cfg.home_dir);
    tokio::task::spawn_blocking(move || {
        struct ResetGuard;
        impl Drop for ResetGuard {
            fn drop(&mut self) {
                IN_FLIGHT.store(false, std::sync::atomic::Ordering::Release);
            }
        }
        let _guard = ResetGuard;
        let sessions = match store.list_sessions() {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("session archive: list failed: {e}");
                return;
            }
        };
        let mut snapshots = Vec::with_capacity(sessions.len());
        for info in sessions {
            let messages = store.messages(&info.id).unwrap_or_default();
            snapshots.push(StoredSessionSnapshot { info, messages });
        }
        if let Err(e) = sync_session_file(&path, &snapshots) {
            tracing::warn!("session archive sync failed: {e}");
        }
    });
}

#[allow(dead_code)]
fn preview_of(messages: &[Message]) -> String {
    for message in messages {
        if message.role != Role::User {
            continue;
        }
        for block in &message.content {
            if let ContentBlock::Text { text } = block {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let collapsed = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
                    return collapsed.chars().take(96).collect();
                }
            }
        }
    }
    String::new()
}

/// Lightweight copy of the user-facing preference for macOS/Linux/Windows.
fn open_browser(url: &str) {
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("open", &[url])]
    } else if cfg!(target_os = "windows") {
        &[("cmd", &["/c", "start", "", url])]
    } else {
        &[("xdg-open", &[url])]
    };
    for (program, args) in candidates {
        let mut cmd = std::process::Command::new(program);
        cmd.args(*args);
        cmd.stdout(std::process::Stdio::null());
        cmd.stderr(std::process::Stdio::null());
        if cmd.spawn().is_ok() {
            break;
        }
    }
}

fn login_prompt_text(prompt: &LoginPrompt) -> String {
    match prompt {
        LoginPrompt::Browser { url, instructions } => {
            if instructions.trim().is_empty() {
                format!("Open this URL in a browser to finish login: {url}")
            } else {
                format!("Open this URL in a browser to finish login: {url} ({instructions})")
            }
        }
        LoginPrompt::DeviceCode {
            user_code,
            verification_uri,
            ..
        } => format!("Open {verification_uri} and enter code {user_code}"),
        LoginPrompt::Progress(text) => text.clone(),
    }
}

/// Run a login flow in the background and report progress back to the TUI loop.
async fn run_login_task(
    home: std::path::PathBuf,
    provider: String,
    method: LoginMethod,
    tx: mpsc::UnboundedSender<LoginUiEvent>,
) {
    let result = match method {
        LoginMethod::ApiKey { key } => {
            match LoginFlow::start_api_key(&home, &provider, &key).await {
                Ok(mut flow) => flow
                    .wait_for_token()
                    .await
                    .map(|_| format!("logged in to {provider} with an API key")),
                Err(e) => Err(e),
            }
        }
        LoginMethod::OAuth => {
            let kind = oauth_flow_kind(&provider);
            let started = match kind {
                Some(OAuthFlowKind::DeviceCode) => {
                    LoginFlow::start_device_code(&home, &provider).await
                }
                _ => LoginFlow::start_pkce(&home, &provider).await,
            };
            match started {
                Ok(mut flow) => {
                    let prompt = login_prompt_text(flow.prompt());
                    let _ = tx.send(LoginUiEvent::Notice(prompt));
                    if let Some(url) = flow.browser_url() {
                        open_browser(url);
                    }
                    if let Some((_code, verification_uri)) = flow.device_code() {
                        open_browser(verification_uri);
                    }
                    flow.wait_for_token()
                        .await
                        .map(|_| format!("logged in to {provider}"))
                }
                Err(e) => Err(e),
            }
        }
    };
    let _ = tx.send(LoginUiEvent::Done {
        provider,
        result: result.map_err(|e| e.to_string()),
    });
}

fn model_choices(env: &SessionEnv) -> Vec<ModelChoice> {
    let mut models = env.catalog.models();
    models.sort_by(|a, b| {
        a.provider
            .as_str()
            .cmp(b.provider.as_str())
            .then_with(|| a.id.cmp(&b.id))
    });
    let scoped = &env.cfg.scoped_models;
    let is_active =
        |provider: &str, id: &str| provider == env.model.provider.as_str() && id == env.model.id;
    models
        .into_iter()
        .filter(|m| {
            scoped.is_empty()
                || is_active(m.provider.as_str(), &m.id)
                || scoped
                    .iter()
                    .any(|r| r == &format!("{}/{}", m.provider.as_str(), m.id))
        })
        .map(|m| ModelChoice {
            active: is_active(m.provider.as_str(), &m.id),
            context_window: (m.context_window > 0).then_some(m.context_window as u32),
            badge: Some(m.provider.as_str().to_string()),
            label: m.id.clone(),
            model: m.id,
            provider: m.provider.as_str().to_string(),
        })
        .collect()
}

fn session_choices(env: &SessionEnv) -> Vec<SessionChoice> {
    let Some(store) = &env.store else {
        return Vec::new();
    };
    let _ = store.prune_empty_sessions(Some(&env.session_id));
    let Ok(sessions) = store.list_sessions() else {
        return Vec::new();
    };
    sessions
        .into_iter()
        .map(|info| {
            let message_count = store.entry_count(&info.id).unwrap_or(0) as usize;
            let preview = store
                .first_user_preview(&info.id, 96)
                .ok()
                .flatten()
                .unwrap_or_default();
            SessionChoice {
                id: info.id.clone(),
                timestamp: info.updated_at.format("%Y-%m-%d %H:%M").to_string(),
                message_count,
                preview,
            }
        })
        .collect()
}

/// Session tree rows for the `/tree` modal (pre-order, active session marked).
fn tree_choices(env: &SessionEnv) -> Vec<TreeChoice> {
    let Some(store) = &env.store else {
        return Vec::new();
    };
    match store.session_tree(&env.session_id) {
        Ok(nodes) => nodes
            .into_iter()
            .map(|node| {
                let preview = node
                    .title
                    .clone()
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| node.preview.clone());
                TreeChoice {
                    active: node.id == env.session_id,
                    id: node.id,
                    parent_id: node.parent_session_id,
                    depth: node.depth,
                    timestamp: node.updated_at.format("%Y-%m-%d %H:%M").to_string(),
                    preview,
                }
            })
            .collect(),
        Err(_) => session_choices(env)
            .into_iter()
            .map(|c| TreeChoice {
                active: c.id == env.session_id,
                id: c.id,
                parent_id: None,
                depth: 0,
                timestamp: c.timestamp,
                preview: c.preview,
            })
            .collect(),
    }
}

async fn provider_choices(env: &SessionEnv) -> Vec<ProviderChoice> {
    let mut providers = env.catalog.providers();
    for id in porcupine_auth::providers::oauth_provider_ids() {
        if !providers.iter().any(|p| p == &id) {
            providers.push(id);
        }
    }
    list_provider_statuses_for_home(&env.cfg.home_dir, &providers)
        .await
        .into_iter()
        .map(|status| ProviderChoice {
            provider: status.provider.clone(),
            configured: status.configured,
            source: status.source.clone(),
            supports_oauth: status.supports_oauth,
        })
        .collect()
}

async fn refresh_choices(env: &SessionEnv, app: &mut TuiApp) {
    app.set_model_choices(model_choices(env));
    app.set_session_choices(session_choices(env));
    app.set_tree_choices(tree_choices(env));
    app.set_scoped_models(env.cfg.scoped_models.clone());
    app.set_login_choices(provider_choices(env).await);
    app.set_thinking_level(env.cfg.thinking_level.as_str());
}

async fn apply_subagent_model(
    cfg: &Config,
    catalog: &ModelCatalog,
    resolver: &CredentialResolver,
    runtime: &AgentRuntime,
) {
    let Some(spec) = cfg
        .subagent_model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        runtime.set_subagent_model(None, None);
        return;
    };
    let found = if let Some((prov, mid)) = spec.split_once('/') {
        catalog.find(Some(prov), mid)
    } else {
        catalog.find(None, spec)
    };
    let Some(sub_model) = found else {
        runtime.set_subagent_model(None, None);
        return;
    };
    let api_key = resolver
        .resolve(sub_model.provider.as_str())
        .await
        .map(|c| c.value);
    let provider: Arc<dyn porcupine_core::Provider> = Arc::new(AiProvider::new(ProviderConfig {
        api_key,
        base_url_override: cfg.base_url.clone(),
        runtime_session_id: None,
        timeout_secs: cfg.request_timeout_secs,
        max_retries: cfg.max_retries,
        user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
    }));
    runtime.set_subagent_model(Some(sub_model), Some(provider));
}

fn format_compact_duration(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn format_schedule_short(schedule: &TaskSchedule) -> String {
    match schedule {
        TaskSchedule::Interval { seconds } => format_compact_duration(seconds.saturating_mul(1000)),
        TaskSchedule::Cron { expr } => expr.clone(),
        TaskSchedule::Once { .. } => "once".to_string(),
    }
}

fn collect_sidebar_tasks(env: &SessionEnv) -> Vec<SidebarTask> {
    let mut rows = Vec::new();
    let bg = env.runtime.registry().background_manager().list();
    let mut finished = Vec::new();
    for task in bg {
        let label = task
            .command
            .lines()
            .next()
            .unwrap_or(&task.id)
            .trim()
            .to_string();
        match task.status {
            BackgroundTaskStatus::Running => rows.push(SidebarTask {
                glyph: "▸",
                active: true,
                is_error: false,
                label,
                detail: format_compact_duration(task.elapsed_ms),
            }),
            BackgroundTaskStatus::Completed => {
                let code = task.exit_code.unwrap_or(0);
                let ok = code == 0;
                finished.push(SidebarTask {
                    glyph: if ok { "✓" } else { "✗" },
                    active: false,
                    is_error: !ok,
                    label,
                    detail: if ok {
                        format_compact_duration(task.elapsed_ms)
                    } else {
                        format!("exit {code}")
                    },
                });
            }
            BackgroundTaskStatus::Killed => finished.push(SidebarTask {
                glyph: "✗",
                active: false,
                is_error: true,
                label,
                detail: "killed".to_string(),
            }),
            BackgroundTaskStatus::TimedOut => finished.push(SidebarTask {
                glyph: "✗",
                active: false,
                is_error: true,
                label,
                detail: "timeout".to_string(),
            }),
        }
    }
    let keep_finished = finished.len().saturating_sub(3);
    rows.extend(finished.into_iter().skip(keep_finished).rev());
    for task in env.tasks.list().into_iter().filter(|t| t.enabled) {
        let label = if task.title.trim().is_empty() {
            task.id
        } else {
            task.title
        };
        rows.push(SidebarTask {
            glyph: "○",
            active: false,
            is_error: false,
            label,
            detail: format_schedule_short(&task.schedule),
        });
    }
    rows
}

fn sync_model_thinking(env: &mut SessionEnv, app: &mut TuiApp) {
    let supported = env.model.supported_thinking_levels();
    let clamped = env.model.clamp_thinking_level(env.cfg.thinking_level);
    if clamped != env.cfg.thinking_level {
        let prev = env.cfg.thinking_level;
        env.cfg.thinking_level = clamped;
        env.runtime.set_thinking_level(clamped);
        app.push_notice(&format!(
            "thinking adjusted: {prev} → {clamped} ({})",
            env.model.id
        ));
    }
    app.set_thinking_levels(supported.iter().map(|l| l.as_str().to_string()).collect());
    app.set_model(&env.model.id, env.cfg.thinking_level);
    app.set_thinking_level(env.cfg.thinking_level.as_str());
}

async fn make_runtime(
    cfg: &Config,
    model: Model,
    session_id: String,
    store: Option<Arc<SessionStore>>,
    resolver: &CredentialResolver,
    extra_tools: &[Arc<dyn ToolTrait>],
) -> Result<Arc<AgentRuntime>> {
    let api_key = resolver
        .resolve(model.provider.as_str())
        .await
        .map(|c| c.value);
    let provider_config = ProviderConfig {
        api_key,
        base_url_override: cfg.base_url.clone(),
        runtime_session_id: None,
        timeout_secs: cfg.request_timeout_secs,
        max_retries: cfg.max_retries,
        user_agent: Some(format!("porcupine-rs/{}", env!("CARGO_PKG_VERSION"))),
    };
    let provider: Arc<dyn porcupine_core::Provider> = Arc::new(AiProvider::new(provider_config));
    let registry = build_registry(extra_tools, cfg.deferred_tools);
    let policy = Arc::new(PolicyEngine::new(cfg.mode));
    let agent_cfg = AgentConfig {
        session_id,
        model,
        cwd: cfg.cwd.clone(),
        system_prompt: cfg.system_prompt.clone(),
        max_tokens: cfg.max_tokens,
        temperature: cfg.temperature,
        thinking_level: cfg.thinking_level,
        mode: cfg.mode,
        max_steps: cfg.max_agent_steps,
        max_subagent_concurrency: cfg.subagent_concurrency,
        auto_compact_threshold: cfg.auto_compact_threshold,
        no_session: cfg.no_session,
        session_title: None,
    };
    let deps = AgentDeps {
        provider,
        store,
        registry,
        policy,
        approval: None,
        sandbox: cfg.sandbox,
    };
    let runtime = AgentRuntime::new(agent_cfg, deps)?;
    runtime.set_auto_compact_max_tokens(cfg.auto_compact_max_tokens);
    Ok(runtime)
}

/// Returns true when `cwd` is a broad system/root/home directory (such as `/`
/// or `$HOME`) where auto-snapshotting or eagerly walking thousands of files
/// at startup would stall the TUI and bloat disk usage.
fn is_broad_directory(cwd: &std::path::Path) -> bool {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if canonical.parent().is_none() {
        return true;
    }
    if matches!(
        canonical.to_str(),
        Some("/Users" | "/home" | "/tmp" | "/private/tmp" | "/var" | "/private/var")
    ) {
        return true;
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_path =
            std::fs::canonicalize(&home).unwrap_or_else(|_| std::path::PathBuf::from(&home));
        if canonical == home_path || home_path.starts_with(&canonical) {
            return true;
        }
    }
    false
}

/// One per-turn checkpoint pairing transcript length with its shadow-git workspace snapshot
/// so `/rewind <N>` rolls back BOTH conversation and edited files together.
#[derive(Debug, Clone)]
struct RewindCheckpoint {
    turn: usize,
    preview: String,
    msg_count: usize,
    head_entry_id: Option<i64>,
    snapshot_id: Option<porcupine_storage::snapshot::SnapshotId>,
}

struct SessionEnv {
    cfg: Config,
    catalog: ModelCatalog,
    resolver: CredentialResolver,
    model: Model,
    store: Option<Arc<SessionStore>>,
    session_id: String,
    runtime: Arc<AgentRuntime>,
    mcp: McpManager,
    tasks: Arc<TaskScheduler>,
    ask_callback: Option<Arc<dyn AskQuestionCallback>>,
    extensions: Arc<ExtensionManager>,
    bridges: Arc<BridgeManager>,
    proactivity: Arc<ProactivityEngine>,
    lsp: Arc<LspManager>,
    snapshots: Option<Arc<SnapshotManager>>,
    checkpoints: Arc<std::sync::Mutex<Vec<RewindCheckpoint>>>,
}

async fn init_env(
    cli: &Cli,
    resume_latest: bool,
    allow_missing_credential: bool,
) -> Result<SessionEnv> {
    init_env_with(cli, resume_latest, allow_missing_credential, None).await
}

/// Build the effective MCP config for startup/reload: refreshes any saved OAuth
/// tokens on enabled HTTP servers and auto-discovers any connected presets.
async fn resolve_mcp_config_with_oauth(cfg: &Config) -> Config {
    let mut out = cfg.clone();
    for server in &mut out.mcp_servers {
        if !server.enabled {
            continue;
        }
        if let porcupine_core::McpServerTransport::Http { headers, .. } = &mut server.transport {
            if let Some(tok) =
                porcupine_server::ensure_fresh_mcp_token(&cfg.home_dir, &server.name).await
            {
                headers.insert("Authorization".to_string(), format!("Bearer {tok}"));
            }
        }
    }
    let auto_presets = porcupine_server::auto_discover_connected_presets_with_auth(
        &out.mcp_servers,
        &cfg.home_dir,
    )
    .await;
    out.mcp_servers.extend(auto_presets);
    out
}

async fn init_env_with(
    cli: &Cli,
    resume_latest: bool,
    allow_missing_credential: bool,
    ask_callback: Option<Arc<dyn AskQuestionCallback>>,
) -> Result<SessionEnv> {
    let cfg = prepare_config(cli)?;
    let catalog = load_catalog(&cfg)?;
    let resolver = CredentialResolver::new(&cfg.home_dir);
    let (model, key) = resolve_model_and_key(&cfg, &catalog, &resolver).await?;
    if key.is_none() && !allow_missing_credential {
        return Err(missing_credential_error(model.provider.as_str()));
    }

    let (store, session_id) = if cfg.no_session {
        let sid = cli
            .session
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        (None, sid)
    } else {
        let store = Arc::new(SessionStore::open(&cfg.sessions_db_path())?);
        // Auto-delete any earlier sessions that contain zero messages.
        let _ = store.prune_empty_sessions(cli.session.as_deref());
        let sid = if let Some(s) = &cli.session {
            s.clone()
        } else if resume_latest {
            match store.latest_session()? {
                Some(info) => info.id,
                None => uuid::Uuid::new_v4().to_string(),
            }
        } else {
            uuid::Uuid::new_v4().to_string()
        };
        (Some(store), sid)
    };

    let tasks = TaskScheduler::start(cfg.home_dir.clone());
    tasks.set_runner(Arc::new(RuntimeTaskRunner::new(cfg.clone(), model.clone())));
    let extensions = Arc::new(ExtensionManager::load_all(&cfg, &cfg.home_dir, &cfg.cwd));
    let bridges = Arc::new(BridgeManager::from_config(&cfg.bridges));
    let proactivity = ProactivityEngine::start(cfg.clone(), model.clone(), bridges.clone());
    {
        let pro = proactivity.clone();
        tasks.set_on_complete(Arc::new(move |task, run| {
            let msg = format_task_delivery(&task, &run);
            // Fire a native macOS desktop notification so scheduled tasks
            // (9am tech news, weekly trackers, reminders) surface immediately.
            #[cfg(target_os = "macos")]
            {
                let summary: String = msg
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" — ");
                if !summary.is_empty() {
                    let body: String = summary.chars().take(180).collect();
                    let title = task.title.replace('\\', "\\\\").replace('"', "\\\"");
                    let body = body.replace('\\', "\\\\").replace('"', "\\\"");
                    let script = format!(
                        "display notification \"{body}\" with title \"Porcupine\" subtitle \"{title}\""
                    );
                    let _ = std::process::Command::new("osascript")
                        .args(["-e", &script])
                        .spawn();
                }
            }
            let p = pro.proactivity_config();
            if !p.deliver_tasks {
                return;
            }
            let Some(channel) = pro.resolved_channel() else {
                return;
            };
            if msg.trim().is_empty() {
                return;
            }
            let br = pro.bridges();
            if !br.enabled() {
                return;
            }
            let bridge_name = p.bridge.clone();
            tokio::spawn(async move {
                if let Err(e) = br.send(&bridge_name, &channel, &msg).await {
                    tracing::warn!(
                        task = %task.title,
                        bridge = %bridge_name,
                        error = %e,
                        "failed to deliver scheduled task result"
                    );
                }
            });
        }));
    }
    let lsp = LspManager::from_config(&cfg);
    let snapshots = if cfg.snapshots_enabled && !is_broad_directory(&cfg.cwd) {
        match SnapshotManager::open(&cfg.home_dir, &cfg.cwd) {
            Ok(manager) => {
                let manager = Arc::new(manager);
                let bg = Arc::clone(&manager);
                tokio::task::spawn_blocking(move || {
                    if let Err(e) = bg.ensure_baseline() {
                        tracing::warn!("snapshot baseline failed: {e}");
                    }
                });
                Some(manager)
            }
            Err(e) => {
                tracing::warn!("snapshots unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    // Auto-discover any curated MCP connectors signed in via OAuth or with
    // credentials in the environment, and refresh OAuth headers on enabled servers.
    let mcp_cfg = resolve_mcp_config_with_oauth(&cfg).await;
    let mcp = McpManager::connect_all(&mcp_cfg).await;
    // Automatically download/sync official skills + live tool lists for connected MCPs
    // and prune skills for disconnected ones before the runtime loads resources.
    let _ = porcupine_server::sync_mcp_skills(&cfg.home_dir, &mcp.statuses()).await;
    let extra_tools = build_extra_tools(
        mcp.tools(),
        &tasks,
        ask_callback.clone(),
        &bridges,
        &extensions,
        &lsp,
    );
    let runtime = make_runtime(
        &cfg,
        model.clone(),
        session_id.clone(),
        store.clone(),
        &resolver,
        &extra_tools,
    )
    .await?;
    if let Some(ask) = &ask_callback {
        runtime.set_approval(Some(Arc::new(AskBackedApprovalCallback {
            ask: ask.clone(),
        })));
    }
    // Ensure the runtime reads context/skills with the effective home + workspace.
    runtime.reload_resources(&cfg);
    runtime.set_adaptive_thinking(cfg.adaptive_thinking);
    runtime.set_agent_profiles(profiles::all_profiles(&cfg));
    runtime.configure_subagent_storage(&cfg.home_dir, &session_id);
    apply_subagent_model(&cfg, &catalog, &resolver, &runtime).await;
    let _ = porcupine_tools::capability::index_disk_skills_globally(
        &cfg.home_dir,
        Some(&cfg.cwd),
        &cfg.trusted_projects,
    );
    Ok(SessionEnv {
        cfg,
        catalog,
        resolver,
        model,
        store,
        session_id,
        runtime,
        mcp,
        tasks,
        ask_callback,
        extensions,
        bridges,
        proactivity,
        lsp,
        snapshots,
        checkpoints: Arc::new(std::sync::Mutex::new(Vec::new())),
    })
}

/// Best-effort non-blocking check that ensures the local SearXNG service
/// (`http://127.0.0.1:8888`) is running when Porcupine starts. Never blocks
/// cold start or emits noisy errors; set `PORCUPINE_SEARXNG_AUTOSTART=0` to skip.
fn spawn_ensure_local_searxng() {
    if std::env::var("PORCUPINE_SEARXNG_AUTOSTART")
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "false" | "off"))
        .unwrap_or(false)
    {
        return;
    }
    let Some(base) = porcupine_tools::websearch::resolve_searxng_base() else {
        return;
    };
    let is_local_default = base == "http://127.0.0.1:8888" || base == "http://localhost:8888";
    if !is_local_default {
        return;
    }
    let _ = std::thread::Builder::new()
        .name("porcupine-searxng-ensure".to_string())
        .spawn(|| {
            let addr: std::net::SocketAddr = match "127.0.0.1:8888".parse() {
                Ok(a) => a,
                Err(_) => return,
            };
            if std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(150)).is_ok() {
                return;
            }
            let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
                return;
            };
            #[cfg(target_os = "macos")]
            {
                let plist = std::env::var_os("PORCUPINE_SEARXNG_PLIST")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        home.join("Library/LaunchAgents/com.porcupine.searxng.plist")
                    });
                if plist.is_file() {
                    let label = plist
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("com.porcupine.searxng");
                    let uid = std::process::Command::new("id")
                        .arg("-u")
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                        .unwrap_or_default();
                    if !uid.is_empty() {
                        let target = format!("gui/{uid}/{label}");
                        let ok = std::process::Command::new("launchctl")
                            .args(["kickstart", "-k", &target])
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                        if ok {
                            return;
                        }
                        let loaded = std::process::Command::new("launchctl")
                            .arg("bootstrap")
                            .arg(format!("gui/{uid}"))
                            .arg(&plist)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status()
                            .map(|s| s.success())
                            .unwrap_or(false);
                        if loaded {
                            return;
                        }
                    }
                }
            }
            for rel in [
                ".porcupine-rs/services/searxng/run-searxng.zsh",
                ".porcupine/services/searxng/run-searxng.zsh",
            ] {
                let script = home.join(rel);
                if script.is_file() {
                    let _ = std::process::Command::new(&script)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .spawn();
                    return;
                }
            }
        });
}

async fn run_headless(cli: &Cli, prompt: &str) -> Result<()> {
    spawn_ensure_local_searxng();
    let mut env = init_env(cli, false, false).await?;
    capture_turn_snapshot(&env, "turn");
    let outcome = env.runtime.run_turn(prompt).await?;
    sync_session_archive(&env);
    env.tasks.shutdown().await;
    env.lsp.shutdown().await;
    env.mcp.shutdown().await;
    if outcome.cancelled {
        return Err(PorcupineError::Cancelled);
    }
    if !outcome.text.is_empty() {
        println!("{}", outcome.text);
    }
    Ok(())
}

async fn run_serve(cli: &Cli) -> Result<()> {
    spawn_ensure_local_searxng();
    let broker = Arc::new(QuestionBroker::new());
    let ask_callback: Arc<dyn AskQuestionCallback> = Arc::new(BrokerAskCallback {
        broker: broker.clone(),
    });
    let mut env = init_env_with(cli, true, false, Some(ask_callback)).await?;
    env.runtime.set_llm_auto_gate(true);
    let clamped = env.model.clamp_thinking_level(env.cfg.thinking_level);
    if clamped != env.cfg.thinking_level {
        env.cfg.thinking_level = clamped;
        env.runtime.set_thinking_level(clamped);
    }
    let gui_dir = cli.web_dir.clone().or_else(|| {
        let dir = env.cfg.home_dir.join("gui");
        dir.is_dir().then_some(dir)
    });
    let server_cfg = ServerConfig {
        bind: cli.bind.clone().unwrap_or_else(|| "127.0.0.1".to_string()),
        port: env.cfg.server_port,
        web_dir: gui_dir.clone(),
        cors_any: false,
        api_token: cli
            .token
            .clone()
            .or_else(|| std::env::var("PORCUPINE_SERVER_TOKEN").ok())
            .filter(|t| !t.trim().is_empty()),
    };
    // Hand the connected MCP manager to the server and proactivity engine so
    // `/api/mcp/*` and `mcp_poll` event triggers both share live MCP handles.
    let mcp_for_state = std::mem::replace(&mut env.mcp, McpManager::new());
    let mcp_shared = Arc::new(tokio::sync::Mutex::new(mcp_for_state));
    env.proactivity.set_mcp_manager(mcp_shared.clone());
    let mut state = AppState::new(env.runtime.clone(), env.store.clone())
        .with_config(env.cfg.clone())
        .with_catalog(env.catalog.clone())
        .with_tasks(env.tasks.clone())
        .with_mcp(mcp_shared.clone())
        .with_questions(broker.clone());
    if let Some(snapshots) = env.snapshots.take() {
        state = state.with_snapshots(snapshots);
    }
    // Bridges: poll/stream configured bridges; inbound messages support remote
    // `!commands`, busy follow-up queueing, reactions, typing heartbeats, and threaded replies.
    let (bridge_tx, mut bridge_rx) =
        mpsc::unbounded_channel::<porcupine_server::bridges::BridgeInbound>();
    let bridge_handles = env.bridges.start_polling(bridge_tx);
    let serve_turn_slot = state.turn_lock.clone();
    let inbound_task = {
        let bctx = BridgeCmdContext {
            rt: env.runtime.clone(),
            bridges: env.bridges.clone(),
            tasks: env.tasks.clone(),
            proactivity: env.proactivity.clone(),
            snapshots: env.snapshots.clone(),
            catalog: env.catalog.clone(),
            home_dir: env.cfg.home_dir.clone(),
            cwd: env.cfg.cwd.clone(),
            slot: serve_turn_slot.clone(),
        };
        tokio::spawn(async move {
            while let Some(msg) = bridge_rx.recv().await {
                dispatch_bridge_inbound(msg, bctx.clone());
            }
        })
    };
    let catalog_sync_task = {
        let cache_dir = env.cfg.home_dir.join("catalog");
        let disabled = std::env::var("PORCUPINE_OFFLINE").is_ok()
            || std::env::var("PORCUPINE_NO_AUTO_REFRESH").is_ok();
        tokio::spawn(async move {
            if disabled {
                return;
            }
            let mut interval = tokio::time::interval(porcupine_ai::catalog::DEFAULT_REFRESH_TTL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                let _ = ModelCatalog::refresh_if_stale(
                    &cache_dir,
                    porcupine_ai::catalog::DEFAULT_REFRESH_TTL,
                )
                .await;
            }
        })
    };
    let handle = serve_http_with(server_cfg, state).await?;
    println!("porcupine-rs server listening on {}", handle.url());
    println!("  health: {}/api/health", handle.url());
    println!("  events: {}/api/events", handle.url());
    println!("  ws:     {}", handle.ws_url());
    println!("  web:    {} (Ember Neon cockpit)", handle.url());
    if let Some(dir) = &gui_dir {
        println!("  gui:    {} (serving {})", handle.url(), dir.display());
    }
    tokio::signal::ctrl_c()
        .await
        .map_err(|e| PorcupineError::Other(format!("signal handler: {e}")))?;
    handle.stop().await;
    catalog_sync_task.abort();
    inbound_task.abort();
    for h in bridge_handles {
        h.abort();
    }
    env.proactivity.shutdown();
    env.bridges.shutdown().await;
    env.tasks.shutdown().await;
    env.lsp.shutdown().await;
    mcp_shared.lock().await.shutdown().await;
    env.mcp.shutdown().await;
    Ok(())
}

async fn run_login(cli: &Cli, provider: &str) -> Result<()> {
    let cfg = prepare_config(cli)?;
    interactive_login(&cfg.home_dir, provider, None).await?;
    println!(
        "saved API key for {provider} in {}",
        cfg.auth_path().display()
    );
    Ok(())
}

fn run_models(cli: &Cli, query: Option<&str>) -> Result<()> {
    let cfg = prepare_config(cli)?;
    let catalog = load_catalog(&cfg)?;
    let q = query.map(|s| s.to_ascii_lowercase());
    let mut count = 0usize;
    for m in catalog.models() {
        let full = m.full_ref();
        if let Some(q) = &q {
            if !full.to_ascii_lowercase().contains(q) && !m.name.to_ascii_lowercase().contains(q) {
                continue;
            }
        }
        println!(
            "{}\t{}\tctx {}\t{}",
            full,
            m.display_name(),
            m.context_window,
            m.api.as_str()
        );
        count += 1;
    }
    println!("{count} models");
    Ok(())
}

fn build_tui_options(cfg: &Config, model: &Model, runtime: &AgentRuntime) -> TuiOptions {
    let tools = runtime.registry().names().len();
    TuiOptions {
        cwd: cfg.cwd.clone(),
        git_branch: detect_git_branch(&cfg.cwd),
        model_label: model.id.clone(),
        thinking_level: cfg.thinking_level,
        mode: cfg.mode,
        hud_mode: cfg.hud_mode,
        version: env!("CARGO_PKG_VERSION").to_string(),
        startup_summary: format!(
            "session {} · {} tools · {}",
            short_id(&runtime.session_id()),
            tools,
            cfg.home_dir.display()
        ),
    }
}

/// Rebuild the runtime for a (possibly new) session/model/provider and reset TUI feeds.
async fn rebind_runtime(
    env: &mut SessionEnv,
    app: &mut TuiApp,
    events_rx: &mut broadcast::Receiver<porcupine_core::AgentEvent>,
    new_model: Option<Model>,
    new_session_id: Option<String>,
) -> Result<()> {
    if let Some(m) = &new_model {
        env.model = m.clone();
    }
    if let Some(sid) = &new_session_id {
        env.session_id = sid.clone();
    }
    let extra_tools = build_extra_tools(
        env.mcp.tools(),
        &env.tasks,
        env.ask_callback.clone(),
        &env.bridges,
        &env.extensions,
        &env.lsp,
    );
    let runtime = make_runtime(
        &env.cfg,
        env.model.clone(),
        env.session_id.clone(),
        env.store.clone(),
        &env.resolver,
        &extra_tools,
    )
    .await?;
    if let Some(ask) = &env.ask_callback {
        runtime.set_approval(Some(Arc::new(AskBackedApprovalCallback {
            ask: ask.clone(),
        })));
    }
    runtime.reload_resources(&env.cfg);
    runtime.set_adaptive_thinking(env.cfg.adaptive_thinking);
    runtime.set_llm_auto_gate(true);
    runtime.set_agent_profiles(profiles::all_profiles(&env.cfg));
    runtime.configure_subagent_storage(&env.cfg.home_dir, &env.session_id);
    apply_subagent_model(&env.cfg, &env.catalog, &env.resolver, &runtime).await;
    // Keep scheduled-task runs on the active model.
    env.tasks.set_runner(Arc::new(RuntimeTaskRunner::new(
        env.cfg.clone(),
        env.model.clone(),
    )));
    env.proactivity.update_model(env.model.clone());
    env.proactivity.update_config(env.cfg.clone());
    *events_rx = runtime.subscribe();
    env.runtime = runtime;
    let rt = &env.runtime;
    app.set_mode(env.cfg.mode);
    app.set_plan(rt.plan());
    app.set_subagents(rt.subagents());
    app.set_context_window(env.model.context_window);
    app.set_usage(
        rt.usage(),
        rt.last_prompt_tokens(),
        env.model.context_window,
        rt.cost_usd(),
    );
    sync_model_thinking(env, app);
    app.set_sidebar_tasks(collect_sidebar_tasks(env));
    Ok(())
}

/// Resume a session by exact id or prefix, rebuilding the runtime and TUI.
async fn try_resume_session(
    env: &mut SessionEnv,
    app: &mut TuiApp,
    events_rx: &mut broadcast::Receiver<porcupine_core::AgentEvent>,
    lookup: &str,
) {
    let Some(store) = &env.store else {
        app.push_notice("session persistence is disabled (--no-session)");
        return;
    };
    match store.list_sessions() {
        Ok(list) => {
            let found = list
                .iter()
                .find(|s| s.id == lookup)
                .or_else(|| list.iter().find(|s| s.id.starts_with(lookup)));
            match found {
                Some(info) => {
                    let sid = info.id.clone();
                    match rebind_runtime(env, app, events_rx, None, Some(sid.clone())).await {
                        Ok(()) => {
                            env.checkpoints
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .clear();
                            app.clear_transcript();
                            app.load_history(&env.runtime.messages());
                            app.push_notice(&format!(
                                "resumed session {} ({} messages)",
                                short_id(&sid),
                                env.runtime.messages().len()
                            ));
                            refresh_choices(env, app).await;
                        }
                        Err(e) => app.push_notice(&format!("failed to resume: {e}")),
                    }
                }
                None => app.push_notice(&format!("no session matching '{lookup}'")),
            }
        }
        Err(e) => app.push_notice(&format!("failed to list sessions: {e}")),
    }
}

/// Resolve a `--cwd`-relative path.
fn resolve_path(cwd: &std::path::Path, raw: &str) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else {
        cwd.join(p)
    }
}

/// Parse `/task add` schedule shorthand: `cron:<expr>`, `interval:<secs>`, `once:<rfc3339>`.
fn parse_schedule_spec(raw: &str) -> Option<TaskSchedule> {
    let t = raw.trim();
    if let Some(expr) = t.strip_prefix("cron:") {
        return Some(TaskSchedule::Cron {
            expr: expr.trim().to_string(),
        });
    }
    if let Some(secs) = t.strip_prefix("interval:") {
        return secs
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|s| *s > 0)
            .map(|seconds| TaskSchedule::Interval { seconds });
    }
    if let Some(at) = t.strip_prefix("once:") {
        return DateTime::parse_from_rfc3339(at.trim())
            .ok()
            .map(|d| TaskSchedule::Once {
                at: d.with_timezone(&Utc),
            });
    }
    None
}

/// Resolve a task by exact id, id prefix, or unique title.
fn resolve_task_id(tasks: &[porcupine_tools::tasks::TaskRecord], key: &str) -> Option<String> {
    if let Some(t) = tasks.iter().find(|t| t.id == key) {
        return Some(t.id.clone());
    }
    if let Some(t) = tasks.iter().find(|t| t.id.starts_with(key)) {
        return Some(t.id.clone());
    }
    let matches: Vec<_> = tasks
        .iter()
        .filter(|t| t.title.eq_ignore_ascii_case(key))
        .collect();
    if matches.len() == 1 {
        Some(matches[0].id.clone())
    } else {
        None
    }
}

/// Parse a `/remind` delay (`+10m`, `30s`, `2h`, `1d`) or an RFC3339 timestamp.
fn parse_remind_at(raw: &str) -> Option<DateTime<Utc>> {
    let t = raw.trim();
    let (body, sign) = match t.strip_prefix('+') {
        Some(rest) => (rest, true),
        None => (t, false),
    };
    let digits_end = body
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(body.len());
    if sign || digits_end > 0 {
        if let Ok(n) = body[..digits_end].parse::<i64>() {
            let unit = &body[digits_end..];
            let secs = match unit {
                "s" | "sec" | "secs" => Some(n),
                "m" | "min" | "mins" => Some(n * 60),
                "h" | "hr" | "hrs" => Some(n * 3600),
                "d" | "day" | "days" => Some(n * 86_400),
                _ => None,
            };
            if let Some(secs) = secs.filter(|s| *s > 0) {
                return Some(Utc::now() + chrono::Duration::seconds(secs));
            }
        }
    }
    DateTime::parse_from_rfc3339(t)
        .ok()
        .map(|d| d.with_timezone(&Utc))
}

/// Switch the TUI + runtime to `session_id` (loads history, refreshes feeds).
async fn switch_session(
    env: &mut SessionEnv,
    app: &mut TuiApp,
    events_rx: &mut broadcast::Receiver<porcupine_core::AgentEvent>,
    session_id: &str,
    notice: &str,
) {
    match rebind_runtime(env, app, events_rx, None, Some(session_id.to_string())).await {
        Ok(()) => {
            app.clear_transcript();
            app.load_history(&env.runtime.messages());
            refresh_choices(env, app).await;
            sync_session_archive(env);
            app.push_notice(&format!("{notice} {}", short_id(session_id)));
        }
        Err(e) => app.push_notice(&format!("failed to switch session: {e}")),
    }
}

/// Fork `source_id` at `at_entry_id` (parsed as i64) and switch to the new branch.
async fn fork_and_switch(
    env: &mut SessionEnv,
    app: &mut TuiApp,
    events_rx: &mut broadcast::Receiver<porcupine_core::AgentEvent>,
    source_id: &str,
    at_entry_id: Option<&str>,
) {
    let Some(store) = &env.store else {
        app.push_notice("session persistence is disabled (--no-session)");
        return;
    };
    let entry = match at_entry_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => match raw.parse::<i64>() {
            Ok(id) => Some(id),
            Err(_) => {
                app.push_notice(&format!("invalid entry id '{raw}'"));
                return;
            }
        },
        None => None,
    };
    match store.fork_session(source_id, entry, None) {
        Ok(info) => {
            let sid = info.id;
            switch_session(env, app, events_rx, &sid, "forked ->").await;
        }
        Err(e) => app.push_notice(&format!("fork failed: {e}")),
    }
}

async fn handle_slash(
    env: &mut SessionEnv,
    app: &mut TuiApp,
    events_rx: &mut broadcast::Receiver<porcupine_core::AgentEvent>,
    name: &str,
    args: &str,
) -> Option<bool> {
    // Returns Some(true) to quit, Some(false)/None to continue.
    let args = args.trim();
    match name {
        "quit" | "exit" => return Some(true),
        "plan" => {
            let trimmed = args.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("edit") {
                app.set_plan(env.runtime.plan());
                app.open_plan_editor();
            } else if trimmed.eq_ignore_ascii_case("show") || trimmed.eq_ignore_ascii_case("text") {
                match env.runtime.plan() {
                    Some(plan) => app.push_notice(&plan.render_text()),
                    None => app.push_notice("no active plan (run /plan to create one)"),
                }
            } else if trimmed.eq_ignore_ascii_case("clear") {
                env.runtime.set_plan(None);
                app.set_plan(None);
                app.push_notice("plan cleared");
            } else if let Some(step_text) = trimmed.strip_prefix("add ") {
                let text = step_text.trim();
                if text.is_empty() {
                    app.push_notice("usage: /plan add <step>");
                } else {
                    let mut plan = env
                        .runtime
                        .plan()
                        .unwrap_or_else(|| porcupine_core::PlanRecord::new("Plan", "", &[]));
                    let next_id = (plan.steps.len() + 1).to_string();
                    plan.steps
                        .push(porcupine_core::PlanStep::new(next_id, text.to_string()));
                    plan.revision = plan.revision.saturating_add(1);
                    plan.updated_at = chrono::Utc::now();
                    env.runtime.set_plan(Some(plan.clone()));
                    app.set_plan(Some(plan));
                    app.push_notice(&format!("plan: added step \"{text}\""));
                }
            } else {
                app.push_notice("usage: /plan [edit|show|add <step>|clear]");
            }
        }
        "subagents" => {
            let arg = args.trim();
            if let Some(key) = arg.strip_prefix("kill ") {
                let key = key.trim();
                if env.runtime.kill_subagent(key) {
                    app.push_notice(&format!("subagent cancelled: {key}"));
                } else {
                    app.push_notice(&format!("no running subagent matching '{key}'"));
                }
            } else if !arg.is_empty() {
                match env.runtime.recall_subagent(arg) {
                    Some(rec) => {
                        let mut out = format!(
                            "subagent {} @{} [{}] steps {}\n",
                            short_id(&rec.id),
                            rec.tag,
                            rec.status.label(),
                            rec.iterations
                        );
                        if let Some(err) = &rec.error {
                            out.push_str(&format!("error: {err}\n"));
                        }
                        out.push_str(rec.output.trim_end());
                        app.push_notice(out.trim_end());
                    }
                    None => app.push_notice(&format!("no subagent matching '{arg}'")),
                }
            } else {
                let runs = env.runtime.subagents();
                let records = env.runtime.subagent_records();
                if runs.is_empty() && records.is_empty() {
                    app.push_notice("no subagents");
                } else {
                    let mut out = String::from("SUBAGENTS\n");
                    for r in runs {
                        out.push_str(&format!(
                            "{} @{} [{}] steps {} · {} · {}\n",
                            r.status.glyph(),
                            r.name,
                            r.status.label(),
                            r.steps,
                            r.last_tool.as_deref().unwrap_or("-"),
                            r.phase
                        ));
                    }
                    for rec in records.iter().take(5) {
                        out.push_str(&format!(
                            "{} @{} [{}] {} steps · /subagents {}\n",
                            rec.status.glyph(),
                            rec.tag,
                            rec.status.label(),
                            rec.iterations,
                            short_id(&rec.id)
                        ));
                    }
                    out.push_str(
                        "/subagents <id|tag> recalls a run · /subagents kill <id|tag> cancels",
                    );
                    app.push_notice(out.trim_end());
                }
            }
        }
        "model" => {
            let mut parts = args.split_whitespace();
            let model_arg = parts.next();
            let thinking_arg = parts.next();
            let mut new_thinking = env.cfg.thinking_level;
            if let Some(t) = thinking_arg {
                match ThinkingLevel::parse(t) {
                    Some(lvl) => new_thinking = lvl,
                    None => {
                        app.push_notice(&format!(
                            "invalid thinking level '{t}' (off|minimal|low|medium|high|xhigh|max)"
                        ));
                        return None;
                    }
                }
            }
            if let Some(spec) = model_arg {
                let (prov, name_part) = if let Some((p, n)) = spec.split_once('/') {
                    (Some(p), n)
                } else {
                    (Some(env.model.provider.as_str()), spec)
                };
                let found = env
                    .catalog
                    .find(prov, name_part)
                    .or_else(|| env.catalog.find(None, spec));
                let Some(new_model) = found else {
                    app.push_notice(&format!("model '{spec}' not found in catalog"));
                    return None;
                };
                if env
                    .resolver
                    .resolve(new_model.provider.as_str())
                    .await
                    .is_none()
                {
                    let notice =
                        missing_model_credential_notice(&env.resolver, new_model.provider.as_str())
                            .await;
                    app.push_notice(&notice);
                    return None;
                }
                let provider_changed = new_model.provider != env.model.provider;
                env.cfg.thinking_level = new_thinking;
                env.cfg.default_provider = Some(new_model.provider.as_str().to_string());
                env.cfg.default_model = Some(new_model.id.clone());
                if provider_changed {
                    if let Err(e) =
                        rebind_runtime(env, app, events_rx, Some(new_model.clone()), None).await
                    {
                        app.push_notice(&format!("failed to switch model: {e}"));
                        return None;
                    }
                    if env.cfg.no_session {
                        app.push_notice("provider changed; no-session history was reset");
                    }
                } else {
                    env.runtime.set_model(new_model.clone());
                    env.runtime.set_thinking_level(new_thinking);
                    env.model = new_model.clone();
                    sync_model_thinking(env, app);
                }
                let _ = env.cfg.save();
                app.push_notice(&format!(
                    "model: {} · thinking {}",
                    new_model.full_ref(),
                    new_thinking
                ));
            } else {
                if new_thinking != env.cfg.thinking_level {
                    env.cfg.thinking_level = new_thinking;
                    env.runtime.set_thinking_level(new_thinking);
                    app.set_model(&env.model.id, new_thinking);
                    let _ = env.cfg.save();
                }
                app.push_notice(&format!(
                    "model: {} · thinking {} · provider {}",
                    env.model.full_ref(),
                    env.cfg.thinking_level,
                    env.model.provider
                ));
                app.push_notice("use /model <model|provider/model> [thinking] to switch");
            }
        }
        "login" => {
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [provider, key] => {
                    match AuthStore::load_at(&env.cfg.auth_path()) {
                        Ok(mut store) => {
                            if let Err(e) =
                                store.set_api_key(provider, key).and_then(|_| store.save())
                            {
                                app.push_notice(&format!("login failed: {e}"));
                            } else {
                                env.resolver.set_override(provider, *key);
                                app.push_notice(&format!(
                                    "saved API key for {} ({})",
                                    provider,
                                    porcupine_auth::redact_secret(key)
                                ));
                                // Rebuild runtime so the provider picks up the new credential.
                                if let Err(e) =
                                    rebind_runtime(env, app, events_rx, None, None).await
                                {
                                    app.push_notice(&format!("runtime reload failed: {e}"));
                                }
                            }
                        }
                        Err(e) => app.push_notice(&format!("auth store error: {e}")),
                    }
                }
                [provider] => {
                    let configured = AuthStore::load_at(&env.cfg.auth_path())
                        .map(|s| s.providers())
                        .unwrap_or_default();
                    if configured.iter().any(|p| p == provider) {
                        app.push_notice(&format!("provider '{provider}' already has a saved key"));
                    }
                    app.push_notice(&format!(
                        "to save a key for {provider}: /login {provider} <api-key>  (or run `porcupine-rs login {provider}` in a terminal)"
                    ));
                }
                _ => {
                    let providers = AuthStore::load_at(&env.cfg.auth_path())
                        .map(|s| s.providers())
                        .unwrap_or_default();
                    app.push_notice(&format!(
                        "configured providers: {}",
                        if providers.is_empty() {
                            "none".to_string()
                        } else {
                            providers.join(", ")
                        }
                    ));
                    app.push_notice(
                        "usage: /login <provider> <api-key>  (or `porcupine-rs login <provider>`)",
                    );
                }
            }
        }
        "new" => {
            // Auto-distill durable lessons from the completed session in the background.
            let prev_rt = env.runtime.clone();
            if prev_rt.messages().len() >= 4 {
                tokio::spawn(async move {
                    let _ = prev_rt.distill_learnings().await;
                });
            }
            let sid = uuid::Uuid::new_v4().to_string();
            match rebind_runtime(env, app, events_rx, None, Some(sid.clone())).await {
                Ok(()) => {
                    env.checkpoints
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    app.clear_transcript();
                    app.set_plan(None);
                    app.set_subagents(Vec::new());
                    app.set_usage(Default::default(), 0, env.model.context_window, 0.0);
                    app.push_notice(&format!("new session {}", short_id(&sid)));
                }
                Err(e) => app.push_notice(&format!("failed to create session: {e}")),
            }
        }
        "resume" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            if args.is_empty() {
                match store.list_sessions() {
                    Ok(list) if !list.is_empty() => {
                        let mut out = String::from("SESSIONS\n");
                        for s in list.iter().take(10) {
                            out.push_str(&format!(
                                "{} · {} · {} msgs? · {}\n",
                                short_id(&s.id),
                                s.model.as_deref().unwrap_or("-"),
                                "",
                                s.updated_at.format("%Y-%m-%d %H:%M")
                            ));
                        }
                        app.push_notice(out.trim_end());
                        app.push_notice("use /resume <session-id-or-prefix>");
                    }
                    Ok(_) => app.push_notice("no saved sessions"),
                    Err(e) => app.push_notice(&format!("failed to list sessions: {e}")),
                }
            } else {
                try_resume_session(env, app, events_rx, args).await;
            }
        }
        "logout" => {
            let provider = args.split_whitespace().next().map(str::to_string);
            match provider {
                Some(p) => match porcupine_auth::logout(&env.cfg.home_dir, &p).await {
                    Ok(true) => {
                        if env.model.provider.as_str() == p
                            || env.cfg.default_provider.as_deref() == Some(p.as_str())
                        {
                            let _ = rebind_runtime(env, app, events_rx, None, None).await;
                        }
                        refresh_choices(env, app).await;
                        app.push_notice(&format!("logged out of {p}"));
                    }
                    Ok(false) => app.push_notice(&format!("no saved credential for '{p}'")),
                    Err(e) => app.push_notice(&format!("logout failed: {e}")),
                },
                None => {
                    let configured: Vec<String> = provider_choices(env)
                        .await
                        .into_iter()
                        .filter(|c| c.configured)
                        .map(|c| c.provider)
                        .collect();
                    if configured.is_empty() {
                        app.push_notice("no saved credentials to log out of");
                    } else {
                        app.push_notice(&format!(
                            "configured providers: {} — use /logout <provider>",
                            configured.join(", ")
                        ));
                    }
                }
            }
        }
        "trust" => {
            let workspace = env.cfg.cwd.clone();
            let canonical = porcupine_agent::resources::normalize_path(&workspace);
            let entry = canonical.to_string_lossy().to_string();
            let raw = workspace.to_string_lossy().to_string();
            if !env
                .cfg
                .trusted_projects
                .iter()
                .any(|p| p == &entry || p == &raw)
            {
                env.cfg.trusted_projects.push(entry.clone());
            }
            match env.cfg.save() {
                Ok(()) => {
                    let loaded = env.runtime.refresh_after_trust(&env.cfg);
                    let _ = rebind_runtime(env, app, events_rx, None, None).await;
                    app.push_notice(&format!(
                        "trusted workspace {} ({} context docs, {} skills)",
                        entry,
                        loaded.docs.len(),
                        loaded.skills.len()
                    ));
                }
                Err(e) => app.push_notice(&format!("failed to save trust: {e}")),
            }
        }
        "mcp" => {
            let trimmed = args.trim();
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            match parts.as_slice() {
                ["reload"] => {
                    let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                    env.mcp.shutdown().await;
                    env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                    let _ = rebind_runtime(env, app, events_rx, None, None).await;
                    refresh_choices(env, app).await;
                    let total: usize = env.mcp.statuses().iter().map(|s| s.tools.len()).sum();
                    app.push_notice(&format!("mcp: reloaded ({total} tools registered)"));
                }
                ["auth", id, rest @ ..] | ["login", id, rest @ ..] => {
                    // Handle Google OAuth (`gmail`, `google-calendar`, `google-drive`, or `google` for all 3).
                    if porcupine_server::is_google_mcp(id) {
                        if let Some(raw_path) = rest.first() {
                            let expanded = if let Some(s) = raw_path.strip_prefix("~/") {
                                std::env::var_os("HOME")
                                    .map(|h| PathBuf::from(h).join(s))
                                    .unwrap_or_else(|| PathBuf::from(raw_path))
                            } else {
                                PathBuf::from(raw_path)
                            };
                            match porcupine_server::import_google_client_file(
                                &env.cfg.home_dir,
                                &expanded,
                            ) {
                                Ok(dest) => app.push_notice(&format!(
                                    "imported Google OAuth client to {}",
                                    dest.display()
                                )),
                                Err(e) => {
                                    app.push_notice(&format!("mcp google OAuth import failed: {e}"));
                                    return Some(false);
                                }
                            }
                        }
                        app.push_notice(&format!(
                            "mcp `{id}`: opening browser for Google OAuth sign-in…"
                        ));
                        match porcupine_server::run_google_oauth_flow(
                            &env.cfg.home_dir,
                            id,
                            |auth_url| {
                                tracing::info!(server = id, url = %auth_url, "google mcp oauth url");
                            },
                        )
                        .await
                        {
                            Ok(rec) => {
                                let target_ids: &[&str] = if id.eq_ignore_ascii_case("google") {
                                    &["gmail", "google-calendar", "google-drive"]
                                } else {
                                    &[id]
                                };
                                let creds_path = env
                                    .cfg
                                    .home_dir
                                    .join(porcupine_server::GOOGLE_CLIENT_FILE)
                                    .display()
                                    .to_string();
                                let tokens_path = env
                                    .cfg
                                    .home_dir
                                    .join(porcupine_server::GOOGLE_TOKENS_FILE)
                                    .display()
                                    .to_string();
                                for tid in target_ids {
                                    if let Some(p) = porcupine_server::find_preset(tid) {
                                        let mut extra = std::collections::BTreeMap::new();
                                        extra.insert(
                                            "GOOGLE_ACCESS_TOKEN".to_string(),
                                            rec.access_token.clone(),
                                        );
                                        extra.insert(
                                            "GOOGLE_OAUTH_TOKENS_PATH".to_string(),
                                            tokens_path.clone(),
                                        );
                                        for var in p.required_env {
                                            extra.insert((*var).to_string(), creds_path.clone());
                                        }
                                        let server_cfg = porcupine_server::preset_to_config_with_oauth(
                                            p,
                                            &extra,
                                            Some(&rec.access_token),
                                        );
                                        env.cfg
                                            .mcp_servers
                                            .retain(|s| !s.name.eq_ignore_ascii_case(p.id));
                                        env.cfg.mcp_servers.push(server_cfg);
                                    }
                                }
                                let _ = env.cfg.save();
                                let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                                env.mcp.shutdown().await;
                                env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                                let _ = rebind_runtime(env, app, events_rx, None, None).await;
                                refresh_choices(env, app).await;
                                app.push_notice(&format!(
                                    "mcp `{id}`: Google OAuth connected and enabled!"
                                ));
                            }
                            Err(e) => {
                                app.push_notice(&format!("mcp `{id}` Google OAuth failed: {e}"));
                            }
                        }
                        return Some(false);
                    }
                    let Some(preset) = porcupine_server::find_preset(id) else {
                        app.push_notice(&format!(
                            "mcp: unknown connector `{id}` (run `/mcp` to see all 20 connectors)"
                        ));
                        return Some(false);
                    };
                    let Some(url) = preset.oauth_url() else {
                        app.push_notice(&format!(
                            "mcp `{}` uses stdio/local auth: {}",
                            preset.id, preset.setup_hint
                        ));
                        return Some(false);
                    };
                    app.push_notice(&format!(
                        "mcp `{}`: opening browser for OAuth 2.1 sign-in…",
                        preset.id
                    ));
                    match porcupine_server::run_mcp_oauth_flow(
                        &env.cfg.home_dir,
                        preset.id,
                        url,
                        |auth_url| {
                            tracing::info!(server = preset.id, url = %auth_url, "mcp oauth url");
                        },
                    )
                    .await
                    {
                        Ok(rec) => {
                            let server_cfg = porcupine_server::preset_to_config_with_oauth(
                                preset,
                                &std::collections::BTreeMap::new(),
                                Some(&rec.access_token),
                            );
                            env.cfg
                                .mcp_servers
                                .retain(|s| !s.name.eq_ignore_ascii_case(preset.id));
                            env.cfg.mcp_servers.push(server_cfg);
                            let _ = env.cfg.save();
                            let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                            env.mcp.shutdown().await;
                            env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                            let _ = rebind_runtime(env, app, events_rx, None, None).await;
                            refresh_choices(env, app).await;
                            let tools = env
                                .mcp
                                .statuses()
                                .into_iter()
                                .find(|s| s.name.eq_ignore_ascii_case(preset.id))
                                .map(|s| s.tools.len())
                                .unwrap_or(0);
                            app.push_notice(&format!(
                                "mcp `{}`: OAuth connected ({tools} tools ready)",
                                preset.id
                            ));
                        }
                        Err(e) => {
                            app.push_notice(&format!("mcp `{}` OAuth failed: {e}", preset.id));
                        }
                    }
                }
                ["logout", id] => {
                    let _ = porcupine_server::remove_mcp_oauth_token(&env.cfg.home_dir, id);
                    for s in &mut env.cfg.mcp_servers {
                        if s.name.eq_ignore_ascii_case(id) {
                            s.enabled = false;
                        }
                    }
                    let _ = env.cfg.save();
                    let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                    env.mcp.shutdown().await;
                    env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                    let _ = rebind_runtime(env, app, events_rx, None, None).await;
                    refresh_choices(env, app).await;
                    app.push_notice(&format!("mcp: signed out and disabled `{id}`"));
                }
                ["enable", id, rest @ ..] => {
                    let Some(preset) = porcupine_server::find_preset(id) else {
                        app.push_notice(&format!(
                            "mcp: unknown connector `{id}` (run `/mcp` to see all 20 connectors)"
                        ));
                        return Some(false);
                    };
                    let mut extra_env = std::collections::BTreeMap::new();
                    for kv in rest {
                        if let Some((k, v)) = kv.split_once('=') {
                            extra_env.insert(k.trim().to_string(), v.trim().to_string());
                        }
                    }
                    let mut oauth_tok =
                        porcupine_server::ensure_fresh_mcp_token(&env.cfg.home_dir, preset.id)
                            .await;
                    let mut server_cfg = porcupine_server::preset_to_config_with_oauth(
                        preset,
                        &extra_env,
                        oauth_tok.as_deref(),
                    );
                    let missing = porcupine_server::missing_env_vars(preset, Some(&server_cfg));
                    if !missing.is_empty() && oauth_tok.is_none() {
                        // Automatically kick off 1-click OAuth for remote HTTP MCPs!
                        if let Some(url) = preset.oauth_url() {
                            app.push_notice(&format!(
                                "mcp `{}`: starting OAuth 2.1 browser sign-in…",
                                preset.id
                            ));
                            match porcupine_server::run_mcp_oauth_flow(
                                &env.cfg.home_dir,
                                preset.id,
                                url,
                                |_| {},
                            )
                            .await
                            {
                                Ok(rec) => {
                                    oauth_tok = Some(rec.access_token);
                                    server_cfg = porcupine_server::preset_to_config_with_oauth(
                                        preset,
                                        &extra_env,
                                        oauth_tok.as_deref(),
                                    );
                                }
                                Err(e) => {
                                    app.push_notice(&format!(
                                        "mcp `{}` OAuth failed: {e} (fallback: {})",
                                        preset.id, preset.setup_hint
                                    ));
                                    return Some(false);
                                }
                            }
                        } else {
                            app.push_notice(&format!(
                                "mcp `{}` needs {}: {} (or `/mcp enable {} {}=<value>`)",
                                preset.id,
                                missing.join(", "),
                                preset.setup_hint,
                                preset.id,
                                missing[0]
                            ));
                            return Some(false);
                        }
                    }
                    env.cfg
                        .mcp_servers
                        .retain(|s| !s.name.eq_ignore_ascii_case(preset.id));
                    env.cfg.mcp_servers.push(server_cfg);
                    if let Err(e) = env.cfg.save() {
                        app.push_notice(&format!("mcp: saved failed: {e}"));
                        return Some(false);
                    }
                    let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                    env.mcp.shutdown().await;
                    env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                    let _ = rebind_runtime(env, app, events_rx, None, None).await;
                    refresh_choices(env, app).await;
                    let tools = env
                        .mcp
                        .statuses()
                        .into_iter()
                        .find(|s| s.name.eq_ignore_ascii_case(preset.id))
                        .map(|s| s.tools.len())
                        .unwrap_or(0);
                    app.push_notice(&format!(
                        "mcp: enabled `{}` ({tools} tools connected)",
                        preset.id
                    ));
                }
                ["disable", id] => {
                    let mut found = false;
                    for s in &mut env.cfg.mcp_servers {
                        if s.name.eq_ignore_ascii_case(id) {
                            s.enabled = false;
                            found = true;
                        }
                    }
                    if !found {
                        if let Some(preset) = porcupine_server::find_preset(id) {
                            let mut disabled = porcupine_server::preset_to_config(
                                preset,
                                &std::collections::BTreeMap::new(),
                            );
                            disabled.enabled = false;
                            env.cfg.mcp_servers.push(disabled);
                        }
                    }
                    let _ = env.cfg.save();
                    let mcp_cfg = resolve_mcp_config_with_oauth(&env.cfg).await;
                    env.mcp.shutdown().await;
                    env.mcp = McpManager::connect_all(&mcp_cfg).await;
                    let _ =
                        porcupine_server::sync_mcp_skills(&env.cfg.home_dir, &env.mcp.statuses())
                            .await;
                    let _ = rebind_runtime(env, app, events_rx, None, None).await;
                    refresh_choices(env, app).await;
                    app.push_notice(&format!("mcp: disabled `{id}`"));
                }
                _ => {
                    let statuses = env.mcp.statuses();
                    let connected_count = statuses.iter().filter(|s| s.connected).count();
                    let total_tools: usize = statuses.iter().map(|s| s.tools.len()).sum();
                    app.push_notice(&format!(
                        "MCP Connectors ({connected_count} connected · {total_tools} tools · 20 built-in presets):"
                    ));
                    for preset in porcupine_server::MCP_CATALOG {
                        let existing = env
                            .cfg
                            .mcp_servers
                            .iter()
                            .find(|s| s.name.eq_ignore_ascii_case(preset.id));
                        let live = statuses
                            .iter()
                            .find(|s| s.name.eq_ignore_ascii_case(preset.id));
                        let has_oauth =
                            porcupine_server::has_mcp_oauth_token(&env.cfg.home_dir, preset.id);
                        let badge = match live {
                            Some(s) if s.connected => {
                                format!("● connected ({} tools)", s.tools.len())
                            }
                            Some(s) if s.error.is_some() => {
                                format!("✗ error: {}", s.error.as_deref().unwrap_or(""))
                            }
                            _ if has_oauth => "● OAuth signed in".to_string(),
                            _ if preset.supports_oauth() => "○ OAuth (1-click)".to_string(),
                            _ => {
                                let miss = porcupine_server::missing_env_vars(preset, existing);
                                if miss.is_empty() {
                                    "○ ready".to_string()
                                } else {
                                    format!("○ needs {}", miss.join(", "))
                                }
                            }
                        };
                        app.push_notice(&format!(
                            "  {:<16} [{:<11}] {} — {}",
                            preset.id, preset.category, badge, preset.description
                        ));
                    }
                    app.push_notice(
                        "usage: /mcp auth <id> · /mcp enable <id> [KEY=VAL] · /mcp disable <id> · /mcp logout <id> · /mcp reload",
                    );
                }
            }
        }
        "compact" => {
            let sub = args;
            if let Some(pct_str) = sub
                .strip_prefix("threshold ")
                .or_else(|| sub.strip_prefix("at "))
            {
                let cleaned = pct_str.trim().trim_end_matches('%');
                match cleaned.parse::<f32>() {
                    Ok(v) if (5.0..=98.0).contains(&v) => {
                        let frac = v / 100.0;
                        env.cfg.auto_compact_threshold = frac;
                        env.runtime.set_auto_compact_threshold(frac);
                        let _ = env.cfg.save();
                        app.push_notice(&format!(
                            "auto-compact threshold set to {:.0}% (saved)",
                            frac * 100.0
                        ));
                    }
                    Ok(v) if (0.05..=0.98).contains(&v) => {
                        env.cfg.auto_compact_threshold = v;
                        env.runtime.set_auto_compact_threshold(v);
                        let _ = env.cfg.save();
                        app.push_notice(&format!(
                            "auto-compact threshold set to {:.0}% (saved)",
                            v * 100.0
                        ));
                    }
                    _ => app.push_notice("usage: /compact threshold <5..98>% (e.g. /compact threshold 85%)"),
                }
            } else if let Some(cap_str) = sub.strip_prefix("cap ") {
                match cap_str.trim().parse::<u64>() {
                    Ok(cap) => {
                        env.cfg.auto_compact_max_tokens = cap;
                        env.runtime.set_auto_compact_max_tokens(cap);
                        let _ = env.cfg.save();
                        if cap == 0 {
                            app.push_notice("auto-compact token cap disabled (using pure % of context window)");
                        } else {
                            app.push_notice(&format!(
                                "auto-compact token cap set to {cap} tokens (saved)"
                            ));
                        }
                    }
                    Err(_) => app.push_notice("usage: /compact cap <tokens|0> (e.g. /compact cap 100000)"),
                }
            } else {
                let outcome = env.runtime.compact_now_with_summary().await;
                if outcome.pruned_entries == 0 {
                    app.push_notice(&format!(
                        "compact: nothing to compact ({} tokens)",
                        outcome.tokens_before
                    ));
                } else {
                    app.push_notice(&format!(
                        "compact: {} -> {} tokens ({} entries, {})",
                        outcome.tokens_before,
                        outcome.tokens_after,
                        outcome.pruned_entries,
                        if outcome.strong { "checkpoint" } else { "micro" }
                    ));
                }
            }
        }
        "tokens" | "cache" => {
            let d = env.runtime.token_diagnostics();
            let cap_label = if d.auto_compact_max_tokens == 0 {
                "uncapped".to_string()
            } else {
                format!("cap {}k", d.auto_compact_max_tokens / 1000)
            };
            app.push_notice(&format!(
                "prefix: system ~{} tok · active tools {} (~{} tok) · deferred {} (~{} tok saved/turn)",
                d.system_tokens_est,
                d.active_tool_count,
                d.active_tool_tokens_est,
                d.deferred_tool_count,
                d.deferred_tool_tokens_saved_est,
            ));
            app.push_notice(&format!(
                "context: {} msgs (~{} est. tok) · last API prompt {} / {} · auto-compact {:.0}% ({cap_label}) · compactions {}",
                d.message_count,
                d.transcript_tokens_est,
                d.last_prompt_tokens,
                d.context_window,
                d.auto_compact_threshold * 100.0,
                d.compactions_count,
            ));
            app.push_notice(&format!(
                "cache: hit {:.1}% · read {} · write {} · uncached {} · cost ${:.4} (saved ~${:.4})",
                d.usage.cache_hit_ratio() * 100.0,
                d.usage.cache_read_tokens,
                d.usage.cache_write_tokens,
                d.usage.input_tokens,
                d.cost_usd,
                d.estimated_cache_savings_usd,
            ));
        }
        "usage" => {
            let u = env.runtime.usage();
            app.push_notice(&format!(
                "usage: input {} · output {} · cache read {} · cache write {} · total {}",
                u.input_tokens,
                u.output_tokens,
                u.cache_read_tokens,
                u.cache_write_tokens,
                u.total_tokens()
            ));
            app.push_notice(&format!(
                "context: window {} tokens · cache hit {:.0}% · cost: ${:.4}",
                env.model.context_window,
                u.cache_hit_ratio() * 100.0,
                env.runtime.cost_usd()
            ));
        }
        "cost" => {
            let u = env.runtime.usage();
            let c = env.model.cost;
            app.push_notice(&format!(
                "cost: ${:.4} total · in ${:.2}/M · out ${:.2}/M · cache read ${:.2}/M · cache write ${:.2}/M",
                env.runtime.cost_usd(),
                c.input,
                c.output,
                c.cache_read,
                c.cache_write
            ));
            app.push_notice(&format!(
                "tokens: input {} · output {} · cache write {} · cache read {} (hit {:.0}%)",
                u.input_tokens,
                u.output_tokens,
                u.cache_write_tokens,
                u.cache_read_tokens,
                u.cache_hit_ratio() * 100.0
            ));
        }
        "hotkeys" => {
            for line in [
                "hotkeys · Enter send · Shift+Enter newline · Tab autocomplete",
                "hotkeys · Ctrl+T toggle thinking · Ctrl+O toggle tool output · Ctrl+B toggle HUD",
                "hotkeys · Ctrl+C cancel · Ctrl+D quit · Esc close modal/interrupt · PgUp/PgDn scroll",
                "hotkeys · super/cmd chords: A select all · C copy · V paste · Z undo · Shift+Z redo",
            ] {
                app.push_notice(line);
            }
        }
        "refresh" => {
            let cache_dir = env.cfg.home_dir.join("catalog");
            match ModelCatalog::refresh_live(&cache_dir).await {
                Ok(count) => match load_catalog(&env.cfg) {
                    Ok(catalog) => {
                        env.catalog = catalog;
                        refresh_choices(env, app).await;
                        app.push_notice(&format!(
                            "refresh: catalog updated ({count} models cached), model picker reloaded"
                        ));
                    }
                    Err(e) => {
                        app.push_notice(&format!("refresh: catalog fetched but reload failed: {e}"))
                    }
                },
                Err(e) => app.push_notice(&format!("refresh: catalog fetch failed: {e}")),
            }
        }
        "mode" | "modes" => {
            let new_mode = if args.is_empty() {
                env.cfg.mode.cycle()
            } else {
                match InteractionMode::parse(args) {
                    Some(m) => m,
                    None => {
                        app.push_notice("usage: /mode [ask|normal|auto]");
                        return None;
                    }
                }
            };
            env.cfg.mode = new_mode;
            env.runtime.set_mode(new_mode);
            app.set_mode(new_mode);
            let _ = env.cfg.save();
            app.push_notice(&format!("mode: {}", new_mode.label()));
        }
        "adaptive" => {
            let arg = args.trim().to_ascii_lowercase();
            match arg.as_str() {
                "" | "status" => {
                    let state = if env.cfg.adaptive_thinking { "on" } else { "off" };
                    let preview = env
                        .runtime
                        .preview_adaptive_thinking()
                        .map(|l| format!(" (next: {l})"))
                        .unwrap_or_default();
                    app.push_notice(&format!("adaptive reasoning: {state}{preview}"));
                }
                "on" | "true" | "1" | "enable" => {
                    env.cfg.adaptive_thinking = true;
                    env.runtime.set_adaptive_thinking(true);
                    let _ = env.cfg.save();
                    app.push_notice("adaptive reasoning: on (saved)");
                }
                "off" | "false" | "0" | "disable" => {
                    env.cfg.adaptive_thinking = false;
                    env.runtime.set_adaptive_thinking(false);
                    let _ = env.cfg.save();
                    app.push_notice("adaptive reasoning: off (saved)");
                }
                _ => app.push_notice("usage: /adaptive [on|off|status]"),
            }
        }
        "hud" => {
            // Normally handled inside TuiApp; fall back for safety.
            let new_mode = if args.is_empty() {
                env.cfg.hud_mode.cycle()
            } else {
                match HudMode::parse(args) {
                    Some(m) => m,
                    None => {
                        app.push_notice("usage: /hud [cockpit|compact|minimal]");
                        return None;
                    }
                }
            };
            env.cfg.hud_mode = new_mode;
            app.set_hud_mode(new_mode);
            let _ = env.cfg.save();
        }
        "clear" => {
            env.runtime.clear_messages();
            env.checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        "help" => {
            app.push_notice(
                "COMMANDS\n/hud [cockpit|compact|minimal] · /plan · /model [name] [thinking]\n/login <provider> <key> · /new · /resume [id] · /subagents\n/mode [ask|normal|auto] · /clear · /help · /quit\nKeys: Enter send · Alt+Enter newline · Esc/Ctrl+C interrupt · Ctrl+B toggle HUD · Ctrl+D quit",
            );
        }
        "memory" => {
            let store = MemoryStore::new(env.cfg.home_dir.clone());
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["show"] => {
                    for target in [MemoryTarget::User, MemoryTarget::Memory] {
                        match store.entries(target) {
                            Ok(entries) if !entries.is_empty() => {
                                let mut out = format!(
                                    "memory · {} ({} entries)\n",
                                    target.file_name(),
                                    entries.len()
                                );
                                for e in entries.iter().take(12) {
                                    out.push_str(&format!("  - {}\n", e.text));
                                }
                                if entries.len() > 12 {
                                    out.push_str(&format!("  … {} more\n", entries.len() - 12));
                                }
                                app.push_notice(out.trim_end());
                            }
                            Ok(_) => {
                                app.push_notice(&format!("memory · {} (empty)", target.file_name()))
                            }
                            Err(e) => app.push_notice(&format!("memory read failed: {e}")),
                        }
                    }
                }
                ["add", rest @ ..] if !rest.is_empty() => {
                    let (target, text) = match rest.first().and_then(|w| MemoryTarget::parse(w)) {
                        Some(t) => (t, rest[1..].join(" ")),
                        None => (MemoryTarget::Memory, rest.join(" ")),
                    };
                    if text.trim().is_empty() {
                        app.push_notice("usage: /memory add [user|memory] <text>");
                    } else {
                        match store.append(target, text.trim()) {
                            Ok(m) => app.push_notice(&format!(
                                "memory · {} ({} entries) · {}",
                                target.file_name(),
                                m.entries,
                                m.message
                            )),
                            Err(e) => app.push_notice(&format!("memory append failed: {e}")),
                        }
                    }
                }
                ["clear", raw] => match MemoryTarget::parse(raw) {
                    Some(target) => match store.clear(target) {
                        Ok(m) => app.push_notice(&format!(
                            "memory · {} cleared · {}",
                            target.file_name(),
                            m.message
                        )),
                        Err(e) => app.push_notice(&format!("memory clear failed: {e}")),
                    },
                    None => app.push_notice("usage: /memory clear user|memory"),
                },
                _ => app.push_notice(
                    "usage: /memory [show | add [user|memory] <text> | clear user|memory]",
                ),
            }
        }
        "projects" => {
            let store = ProjectsStore::new(env.cfg.home_dir.clone());
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["list"] => match store.list() {
                    Ok(list) if !list.is_empty() => {
                        let mut out = String::from("projects:\n");
                        for p in &list {
                            out.push_str(&format!("  {} — {}", p.name, p.path));
                            if !p.description.trim().is_empty() {
                                out.push_str(&format!(" · {}", p.description));
                            }
                            out.push('\n');
                        }
                        app.push_notice(out.trim_end());
                    }
                    Ok(_) => app.push_notice("no projects (use /projects add <path> [name])"),
                    Err(e) => app.push_notice(&format!("projects read failed: {e}")),
                },
                ["add", path, rest @ ..] => {
                    let resolved = resolve_path(&env.cfg.cwd, path);
                    let name = (!rest.is_empty()).then(|| rest.join(" "));
                    match store.add(&resolved, name.as_deref(), None) {
                        Ok(outcome) => app.push_notice(&format!(
                            "project {}: {} — {}",
                            if outcome.created { "added" } else { "updated" },
                            outcome.record.name,
                            outcome.record.path
                        )),
                        Err(e) => app.push_notice(&format!("project add failed: {e}")),
                    }
                }
                ["remove", rest @ ..] if !rest.is_empty() => {
                    match store.remove(&rest.join(" ")) {
                        Ok(Some(rec)) => app.push_notice(&format!("project removed: {}", rec.name)),
                        Ok(None) => app.push_notice("no matching project"),
                        Err(e) => app.push_notice(&format!("project remove failed: {e}")),
                    }
                }
                ["distill"] => {
                    app.push_notice("learning: distilling durable lessons from this session…");
                    let report = env.runtime.distill_learnings().await;
                    if report.added == 0 {
                        app.push_notice("learning: no new durable lessons found in this session");
                    } else {
                        env.runtime.reload_resources(&env.cfg);
                        let mut out = format!("learning: distilled {} durable item(s):\n", report.added);
                        for item in &report.items {
                            out.push_str(&format!("  + {item}\n"));
                        }
                        app.push_notice(out.trim_end());
                    }
                }
                ["search", rest @ ..] if !rest.is_empty() => {
                    match store.search(&rest.join(" ")) {
                        Ok(list) if list.is_empty() => app.push_notice("no matching projects"),
                        Ok(list) => {
                            let mut out = String::from("projects:\n");
                            for p in &list {
                                out.push_str(&format!("  {} — {}\n", p.name, p.path));
                            }
                            app.push_notice(out.trim_end());
                        }
                        Err(e) => app.push_notice(&format!("project search failed: {e}")),
                    }
                }
                _ => app.push_notice(
                    "usage: /projects [list | add <path> [name] | remove <name|path> | search <query>]",
                ),
            }
        }
        "task" => {
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["list"] => {
                    let tasks = env.tasks.list();
                    if tasks.is_empty() {
                        app.push_notice(
                            "no tasks (usage: /task add <title> | <schedule> | <prompt>)",
                        );
                    } else {
                        let mut out = String::from("tasks:\n");
                        for t in &tasks {
                            out.push_str(&format!("  {}\n", t.render_line()));
                        }
                        app.push_notice(out.trim_end());
                    }
                }
                ["add", rest @ ..] if !rest.is_empty() => {
                    let joined = rest.join(" ");
                    let fields: Vec<&str> = joined.splitn(3, '|').map(str::trim).collect();
                    if fields.len() != 3 {
                        app.push_notice("usage: /task add <title> | <schedule> | <prompt>  (schedule: cron:<expr> | interval:<secs> | once:<rfc3339>)");
                    } else {
                        match parse_schedule_spec(fields[1]) {
                            Some(schedule) => {
                                let new = NewTask::new(
                                    fields[0].to_string(),
                                    fields[2].to_string(),
                                    schedule,
                                );
                                match env.tasks.create(new) {
                                    Ok(rec) => app.push_notice(&format!(
                                        "task created: {}",
                                        rec.render_line()
                                    )),
                                    Err(e) => app.push_notice(&format!("task create failed: {e}")),
                                }
                            }
                            None => app.push_notice(
                                "invalid schedule (use cron:<expr> | interval:<secs> | once:<rfc3339>)",
                            ),
                        }
                    }
                }
                ["cancel", rest @ ..] if !rest.is_empty() => {
                    let key = rest.join(" ");
                    match resolve_task_id(&env.tasks.list(), &key) {
                        Some(id) if env.tasks.cancel(&id) => {
                            app.push_notice(&format!("task cancelled: {}", short_id(&id)))
                        }
                        _ => app.push_notice(&format!("no task matching '{key}'")),
                    }
                }
                ["run", rest @ ..] if !rest.is_empty() => {
                    let key = rest.join(" ");
                    match resolve_task_id(&env.tasks.list(), &key) {
                        Some(id) => match env.tasks.run_now(&id).await {
                            Ok(run) => app.push_notice(&format!(
                                "task run: {} · {}",
                                run.status,
                                run.output.clone().unwrap_or_default()
                            )),
                            Err(e) => app.push_notice(&format!("task run failed: {e}")),
                        },
                        None => app.push_notice(&format!("no task matching '{key}'")),
                    }
                }
                _ => app.push_notice(
                    "usage: /task [list | add <title> | <schedule> | <prompt> | cancel <id|title> | run <id>]",
                ),
            }
        }
        "cron" => {
            let trimmed = args.trim();
            if trimmed.is_empty() || trimmed == "list" {
                let tasks = env.tasks.list();
                let mut out = String::from("tasks:\n");
                for t in &tasks {
                    out.push_str(&format!("  {}\n", t.render_line()));
                }
                if tasks.is_empty() {
                    app.push_notice("no tasks (usage: /cron <m h dom mon dow> <prompt>)");
                } else {
                    app.push_notice(out.trim_end());
                }
            } else {
                let bits: Vec<&str> = trimmed.splitn(6, char::is_whitespace).collect();
                if bits.len() < 6 {
                    app.push_notice("usage: /cron <m h dom mon dow> <prompt>");
                } else {
                    let expr = bits[..5].join(" ");
                    let prompt = bits[5].trim();
                    let title: String = prompt.chars().take(48).collect();
                    match env.tasks.create(NewTask::new(
                        title,
                        prompt.to_string(),
                        TaskSchedule::Cron { expr },
                    )) {
                        Ok(rec) => {
                            app.push_notice(&format!("cron task created: {}", rec.render_line()))
                        }
                        Err(e) => app.push_notice(&format!("cron create failed: {e}")),
                    }
                }
            }
        }
        "remind" => {
            let trimmed = args.trim();
            let mut split = trimmed.splitn(2, char::is_whitespace);
            let when = split.next().unwrap_or("");
            let text = split.next().unwrap_or("").trim();
            if when.is_empty() || text.is_empty() {
                app.push_notice("usage: /remind <+10m | 2h | RFC3339> <text>");
            } else {
                match parse_remind_at(when) {
                    Some(at) => {
                        let title: String = text.chars().take(48).collect();
                        match env.tasks.create(NewTask::new(
                            title,
                            text.to_string(),
                            TaskSchedule::Once { at },
                        )) {
                            Ok(rec) => {
                                app.push_notice(&format!("reminder set: {}", rec.render_line()))
                            }
                            Err(e) => app.push_notice(&format!("remind failed: {e}")),
                        }
                    }
                    None => app
                        .push_notice(&format!("invalid time '{when}' (use +10m, 2h, or RFC3339)")),
                }
            }
        }
        "fork" => {
            let sid = env.session_id.clone();
            fork_and_switch(env, app, events_rx, &sid, Some(args)).await;
        }
        "clone" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            match store.clone_session(&env.session_id) {
                Ok(info) => {
                    let new_id = info.id.clone();
                    switch_session(env, app, events_rx, &new_id, "cloned ->").await;
                }
                Err(e) => app.push_notice(&format!("clone failed: {e}")),
            }
        }
        "tree" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            match store.session_tree(&env.session_id) {
                Ok(nodes) => {
                    let mut out = String::from("session tree:\n");
                    for n in &nodes {
                        let indent = "  ".repeat(n.depth);
                        let mark = if n.id == env.session_id {
                            "●"
                        } else {
                            "├─"
                        };
                        out.push_str(&format!(
                            "{indent}{mark} {} · {} entries\n",
                            short_id(&n.id),
                            n.entry_count
                        ));
                    }
                    app.push_notice(out.trim_end());
                }
                Err(e) => app.push_notice(&format!("session tree failed: {e}")),
            }
        }
        "name" => {
            let title = args.trim();
            match &env.store {
                Some(store) => {
                    if title.is_empty() {
                        match store.get_session(&env.session_id) {
                            Ok(Some(info)) => app.push_notice(&format!(
                                "session name: {}",
                                info.title
                                    .clone()
                                    .filter(|t| !t.trim().is_empty())
                                    .unwrap_or_else(|| "(untitled)".to_string())
                            )),
                            _ => app.push_notice("could not read session"),
                        }
                    } else {
                        match store.rename_session(&env.session_id, title) {
                            Ok(()) => {
                                refresh_choices(env, app).await;
                                app.push_notice(&format!("session renamed: {title}"));
                            }
                            Err(e) => app.push_notice(&format!("rename failed: {e}")),
                        }
                    }
                }
                None => app.push_notice("session persistence is disabled (--no-session)"),
            }
        }
        "session" => {
            let info = match (&env.store, env.store.is_some()) {
                (Some(store), true) => store.get_session(&env.session_id).ok().flatten(),
                _ => None,
            };
            if let Some(info) = info {
                let entries = env
                    .store
                    .as_ref()
                    .and_then(|s| s.entry_count(&info.id).ok())
                    .unwrap_or(0);
                app.push_notice(&format!(
                    "session {} · {} entries · {} messages\nmodel: {} · mode: {} · thinking: {}",
                    short_id(&info.id),
                    entries,
                    env.runtime.messages().len(),
                    env.model.full_ref(),
                    env.cfg.mode.label(),
                    env.cfg.thinking_level.as_str()
                ));
            } else {
                app.push_notice(&format!(
                    "session {} · {} messages · model {}",
                    short_id(&env.session_id),
                    env.runtime.messages().len(),
                    env.model.full_ref()
                ));
            }
        }
        "export" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            let arg = args.trim();
            let as_json = arg.ends_with(".json");
            let default_name = format!(
                "porcupine-session-{}.{}",
                short_id(&env.session_id),
                if as_json { "json" } else { "md" }
            );
            let raw = if arg.is_empty() {
                default_name
            } else {
                arg.to_string()
            };
            let path = resolve_path(&env.cfg.cwd, &raw);
            if as_json {
                match store.export_session_json_to_path(&env.session_id, &path) {
                    Ok(()) => app.push_notice(&format!("exported json: {}", path.display())),
                    Err(e) => app.push_notice(&format!("export failed: {e}")),
                }
            } else {
                match store.export_session_markdown(&env.session_id) {
                    Ok(md) => match std::fs::write(&path, md) {
                        Ok(()) => {
                            app.push_notice(&format!("exported markdown: {}", path.display()))
                        }
                        Err(e) => app.push_notice(&format!("export failed: {e}")),
                    },
                    Err(e) => app.push_notice(&format!("export failed: {e}")),
                }
            }
        }
        "import" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            let raw = args.trim();
            if raw.is_empty() {
                app.push_notice("usage: /import <path>");
            } else {
                let path = resolve_path(&env.cfg.cwd, raw);
                match store.import_session_json_from_path(&path) {
                    Ok(new_id) => {
                        switch_session(env, app, events_rx, &new_id, "imported ->").await;
                    }
                    Err(e) => app.push_notice(&format!("import failed: {e}")),
                }
            }
        }
        "copy" => {
            let text = if args.trim().is_empty() {
                env.runtime
                    .messages()
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::Assistant)
                    .and_then(|m| {
                        m.content.iter().find_map(|b| match b {
                            ContentBlock::Text { text } if !text.trim().is_empty() => {
                                Some(text.clone())
                            }
                            _ => None,
                        })
                    })
                    .unwrap_or_default()
            } else {
                args.trim().to_string()
            };
            if text.trim().is_empty() {
                app.push_notice("nothing to copy (give text or have an assistant reply)");
            } else {
                match copy_to_clipboard(&text) {
                    Ok(tool) => app.push_notice(&format!(
                        "copied {} chars to clipboard via {tool}",
                        text.chars().count()
                    )),
                    Err(e) => app.push_notice(&format!("clipboard unavailable: {e}")),
                }
            }
        }
        "init" => {
            let path = env.cfg.cwd.join("AGENTS.md");
            if path.exists() {
                app.push_notice(&format!("AGENTS.md already exists at {}", path.display()));
            } else {
                let template = format!(
                    "# AGENTS.md\n\nProject conventions and instructions for Porcupine.\n\n- Workspace: {}\n- Use /trust to allow this file to load into the system prompt.\n\n## Conventions\n\n- Prefer concrete file paths and verified command output.\n- Keep changes scoped.\n",
                    env.cfg.cwd.display()
                );
                match std::fs::write(&path, template) {
                    Ok(()) => app.push_notice(&format!(
                        "created {} — run /trust to load it into context",
                        path.display()
                    )),
                    Err(e) => app.push_notice(&format!("init failed: {e}")),
                }
            }
        }
        "sandbox" => {
            let next = match args.trim() {
                "on" | "true" | "1" => true,
                "off" | "false" | "0" => false,
                "" => !env.cfg.sandbox,
                other => {
                    app.push_notice(&format!("usage: /sandbox [on|off] (unknown '{other}')"));
                    return None;
                }
            };
            env.cfg.sandbox = next;
            let _ = env.cfg.save();
            let _ = rebind_runtime(env, app, events_rx, None, None).await;
            app.set_sandbox_enabled(next);
            app.push_notice(&format!(
                "sandbox: {} (saved)",
                if next { "on" } else { "off" }
            ));
        }
        "reload" => {
            let loaded = env.runtime.refresh_after_trust(&env.cfg);
            let mut scratch = ToolRegistry::core();
            let mcp_tools = env.mcp.reload(&mut scratch).await;
            match load_catalog(&env.cfg) {
                Ok(catalog) => env.catalog = catalog,
                Err(e) => app.push_notice(&format!("reload: catalog failed: {e}")),
            }
            let _ = rebind_runtime(env, app, events_rx, None, None).await;
            refresh_choices(env, app).await;
            app.push_notice(&format!(
                "reload: {} context docs · {} skills · {} mcp tools",
                loaded.docs.len(),
                loaded.skills.len(),
                mcp_tools
            ));
        }
        "stacks" => {
            let res = env.runtime.resources();
            let query = args.trim().to_lowercase();
            let matched: Vec<String> = res
                .skills
                .iter()
                .filter(|s| {
                    query.is_empty()
                        || s.name.to_lowercase().contains(&query)
                        || s.description.to_lowercase().contains(&query)
                })
                .map(|s| format!("{} — {}", s.name, s.description))
                .collect();
            if matched.is_empty() {
                app.push_notice(&format!("no skills matched '{}'", args.trim()));
            } else {
                let total = matched.len();
                let mut out = format!("skills ({total}):\n");
                for line in matched.iter().take(20) {
                    out.push_str(&format!("  {line}\n"));
                }
                if total > 20 {
                    out.push_str(&format!("  … {} more\n", total - 20));
                }
                app.push_notice(out.trim_end());
            }
        }
        "view" => {
            let raw = args.trim();
            if raw.is_empty() {
                app.push_notice("usage: /view <file.md>");
                return None;
            }
            let expanded = if let Some(rest) = raw.strip_prefix("~/") {
                std::env::var("HOME")
                    .map(|h| std::path::PathBuf::from(h).join(rest))
                    .unwrap_or_else(|_| std::path::PathBuf::from(raw))
            } else {
                std::path::PathBuf::from(raw)
            };
            let full = if expanded.is_absolute() {
                expanded
            } else {
                env.cfg.cwd.join(expanded)
            };
            const MAX_VIEW_BYTES: u64 = 200 * 1024;
            match std::fs::metadata(&full) {
                Ok(meta) if meta.len() > MAX_VIEW_BYTES => {
                    app.push_notice(&format!(
                        "view: file is {} bytes (exceeds 200 KB limit)",
                        meta.len()
                    ));
                }
                Ok(_) => match std::fs::read_to_string(&full) {
                    Ok(content) => {
                        let title = full
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Markdown")
                            .to_string();
                        app.open_markdown_viewer(title, content, Some(full.display().to_string()));
                    }
                    Err(e) => app.push_notice(&format!("view: failed to read '{}': {e}", full.display())),
                },
                Err(e) => app.push_notice(&format!("view: cannot open '{}': {e}", full.display())),
            }
        }
        "proactive" => {
            let trimmed = args.trim();
            let mut parts = trimmed.splitn(2, char::is_whitespace);
            let sub = parts.next().unwrap_or("").to_ascii_lowercase();
            let rest = parts.next().unwrap_or("").trim();
            match sub.as_str() {
                "" | "status" => {
                    app.push_notice(&env.proactivity.status_line());
                }
                "on" | "enable" | "start" => {
                    env.cfg.proactivity.enabled = true;
                    let hb = ProactivityEngine::ensure_heartbeat_file(&env.cfg.home_dir);
                    let _ = env.cfg.save();
                    env.proactivity.update_config(env.cfg.clone());
                    app.push_notice(&format!(
                        "proactive JARVIS mode ON (every {}m) · edit {}",
                        env.cfg.proactivity.interval_mins.max(1),
                        hb.display()
                    ));
                    if env.proactivity.resolved_channel().is_none() {
                        app.push_notice(
                            "tip: run `/proactive channel <discord_channel_id>` and set DISCORD_BOT_TOKEN to receive messages",
                        );
                    }
                }
                "off" | "disable" | "stop" | "pause" => {
                    env.cfg.proactivity.enabled = false;
                    let _ = env.cfg.save();
                    env.proactivity.update_config(env.cfg.clone());
                    app.push_notice(
                        "proactive JARVIS mode OFF (scheduled /cron & /remind still run)",
                    );
                }
                "channel" => {
                    if rest.is_empty() {
                        app.push_notice("usage: /proactive channel <discord_channel_id>");
                    } else {
                        let ch = rest.to_string();
                        env.cfg.proactivity.channel_id = Some(ch.clone());
                        env.cfg.bridges.enabled = true;
                        env.cfg.bridges.discord.enabled = true;
                        if env.cfg.bridges.discord.token.is_none()
                            && env.cfg.bridges.discord.token_env.is_none()
                        {
                            env.cfg.bridges.discord.token_env =
                                Some("DISCORD_BOT_TOKEN".to_string());
                        }
                        if !env.cfg.bridges.discord.allow.contains(&ch) {
                            env.cfg.bridges.discord.allow.push(ch.clone());
                        }
                        env.cfg
                            .bridges
                            .discord
                            .options
                            .insert("default_target".to_string(), ch.clone());
                        let _ = env.cfg.save();
                        env.proactivity.update_config(env.cfg.clone());
                        let new_bridges = Arc::new(BridgeManager::from_config(&env.cfg.bridges));
                        env.proactivity.update_bridges(new_bridges.clone());
                        env.bridges = new_bridges;
                        app.push_notice(&format!(
                            "proactive Discord channel set to {ch} (bridges enabled; uses DISCORD_BOT_TOKEN)"
                        ));
                    }
                }
                "interval" => {
                    if let Ok(mins) = rest.parse::<u64>() {
                        let mins = mins.max(1);
                        env.cfg.proactivity.interval_mins = mins;
                        let _ = env.cfg.save();
                        env.proactivity.update_config(env.cfg.clone());
                        app.push_notice(&format!("proactive heartbeat interval set to {mins}m"));
                    } else {
                        app.push_notice("usage: /proactive interval <minutes> (e.g. 15)");
                    }
                }
                "now" | "run" | "ping" => {
                    app.push_notice("running proactive heartbeat tick...");
                    match env.proactivity.trigger_now().await {
                        Ok(TickOutcome::Sent(text)) => {
                            let preview: String = text.chars().take(120).collect();
                            app.push_notice(&format!("proactive sent to Discord: {preview}"));
                        }
                        Ok(TickOutcome::Silent) => {
                            app.push_notice("proactive tick: HEARTBEAT_OK (nothing to report)");
                        }
                        Ok(TickOutcome::Deduplicated) => {
                            app.push_notice(
                                "proactive tick: skipped duplicate alert within cooldown",
                            );
                        }
                        Ok(TickOutcome::EmptyChecklist) => {
                            app.push_notice("proactive tick: HEARTBEAT.md has no active lines");
                        }
                        Ok(TickOutcome::NoChannel(reason)) => {
                            app.push_notice(&format!("proactive: {reason}"));
                        }
                        Err(e) => {
                            app.push_notice(&format!("proactive tick failed: {e}"));
                        }
                    }
                }
                other => {
                    app.push_notice(&format!(
                        "unknown /proactive subcommand `{other}` (use: on | off | now | status | channel <id> | interval <mins>)"
                    ));
                }
            }
        }
        "parity" => {
            let tools = env.runtime.registry().names().len();
            let skills = env.runtime.resources().skills.len();
            let commands = porcupine_tui::SLASH_COMMANDS.len();
            let themes = porcupine_tui::theme::theme_names().len();
            let models = env.catalog.len();
            let statuses = env.mcp.statuses();
            let mcp_connected = statuses.iter().filter(|s| s.connected).count();
            let mcp_total = statuses.len();
            let tasks = env.tasks.list().len();
            let sessions = env
                .store
                .as_ref()
                .and_then(|s| s.list_sessions().ok())
                .map(|v| v.len())
                .unwrap_or(0);
            let configured = provider_choices(env)
                .await
                .into_iter()
                .filter(|c| c.configured)
                .count();
            app.push_notice(&format!(
                "parity: {tools} tools · {commands} commands · {themes} themes · {models} models ({configured} providers ready) · {skills} skills · mcp {mcp_connected}/{mcp_total} connected · {tasks} tasks · {sessions} sessions"
            ));
        }
        "guide" => {
            for line in [
                "porcupine-rs guide",
                "setup: /model /theme /login /resume /tree /settings /scoped-models /trust",
                "session: /new /name /session /compact /cost /usage /export /import /share /fork /clone /copy /kill",
                "workspace: /memory /learning /projects /task /cron /remind /stacks /extract-stack /craft-stack",
                "extend: /extensions /bridges /email /x /voice /sandbox /reload /mcp /init /view /trace /auto /reasoning /parity",
                "composer: type @path to attach a workspace file · /help lists every command",
            ] {
                app.push_notice(line);
            }
        }
        "reasoning-show" => {
            let last = env
                .runtime
                .last_effective_thinking()
                .map(|l| l.as_str().to_string())
                .unwrap_or_else(|| "none yet".to_string());
            let preview = env
                .runtime
                .preview_adaptive_thinking()
                .map(|l| l.as_str().to_string())
                .unwrap_or_else(|| "-".to_string());
            app.push_notice(&format!(
                "reasoning: thinking {} · adaptive {} · last effective {} · next preview {}",
                env.cfg.thinking_level.as_str(),
                if env.cfg.adaptive_thinking { "on" } else { "off" },
                last,
                preview
            ));
        }
        "restart" => match rebind_runtime(env, app, events_rx, None, None).await {
            Ok(()) => app.push_notice("restarted runtime (session history preserved)"),
            Err(e) => app.push_notice(&format!("restart failed: {e}")),
        },
        "update" => {
            app.push_notice(&format!(
                "porcupine-rs v{} · update with `git pull && cargo build --release -p porcupine-cli` or `cargo install --path crates/porcupine-cli`",
                env!("CARGO_PKG_VERSION")
            ));
        }
        "changelog" => {
            for line in [
                "changelog · recent sprints:",
                "  P2C `runtime extensions, 6 bridges, inline images, selection copy, adaptive reasoning, learning, show_markdown, 3-column help`",
                "  P2B `HTTP/SSE server parity, bidirectional WebSocket, embedded Web GUI, real task runner, /view /trace /auto /reasoning /parity`",
                "  P2A `OAuth refresh, MCP resources/prompts, memory/projects/tasks/ask_question, session branching, subagent recall`",
                "  P1  `markdown/diff rendering, collapsible tool cards, @file completion, /settings modal, live catalog refresh`",
                "  P0  `modal pickers, OAuth login, context/skills loading, MCP tool registration`",
            ] {
                app.push_notice(line);
            }
        }
        "kill" => {
            let target = args.trim();
            if target.eq_ignore_ascii_case("all") {
                env.runtime.cancel();
                let mut killed = 0usize;
                for run in env.runtime.subagents() {
                    if env.runtime.kill_subagent(&run.id) {
                        killed += 1;
                    }
                }
                app.push_notice(&format!(
                    "kill: cancelled main turn and {killed} subagent(s)"
                ));
            } else if !target.is_empty() {
                if env.runtime.kill_subagent(target) {
                    app.push_notice(&format!("kill: stopped subagent {target}"));
                } else {
                    app.push_notice(&format!("kill: no active subagent matching `{target}`"));
                }
            } else {
                env.runtime.cancel();
                let active_subs: Vec<String> = env
                    .runtime
                    .subagents()
                    .into_iter()
                    .filter(|r| !r.status.is_terminal())
                    .map(|r| format!("@{}", r.name))
                    .collect();
                if active_subs.is_empty() {
                    app.push_notice("kill: cancelled the running turn");
                } else {
                    app.push_notice(&format!(
                        "kill: cancelled main turn (active subagents still running: {} — use `/kill @<name>` or `/kill all`)",
                        active_subs.join(", ")
                    ));
                }
            }
        }
        "share" => {
            let Some(store) = &env.store else {
                app.push_notice("session persistence is disabled (--no-session)");
                return None;
            };
            let name = format!("porcupine-share-{}.md", short_id(&env.session_id));
            let path = resolve_path(&env.cfg.cwd, &name);
            match store.export_session_markdown(&env.session_id) {
                Ok(md) => match std::fs::write(&path, md) {
                    Ok(()) => app.push_notice(&format!(
                        "share: exported to {} (no remote upload configured)",
                        path.display()
                    )),
                    Err(e) => app.push_notice(&format!("share failed: {e}")),
                },
                Err(e) => app.push_notice(&format!("share failed: {e}")),
            }
        }
        "extract-stack" => {
            let name = args.trim();
            if name.is_empty() {
                app.push_notice("usage: /extract-stack <name>");
            } else {
                match stacks::extract_stack(
                    &env.cfg.home_dir,
                    name,
                    &env.cfg.cwd,
                    &env.runtime.messages(),
                ) {
                    Ok(path) => {
                        env.runtime.refresh_after_trust(&env.cfg);
                        let _ = porcupine_tools::capability::index_disk_skills_globally(
                            &env.cfg.home_dir,
                            Some(&env.cfg.cwd),
                            &env.cfg.trusted_projects,
                        );
                        app.push_notice(&format!(
                            "stack extracted: {} (skills reloaded)",
                            path.display()
                        ));
                    }
                    Err(e) => app.push_notice(&format!("extract-stack failed: {e}")),
                }
            }
        }
        "craft-stack" => {
            let raw = args.trim();
            let parsed = if let Some((n, g)) = raw.split_once('|') {
                Some((n.trim(), g.trim()))
            } else {
                raw.split_once(char::is_whitespace)
                    .map(|(n, g)| (n.trim(), g.trim()))
            };
            match parsed {
                Some((name, goal)) if !name.is_empty() && !goal.is_empty() => {
                    match stacks::craft_stack(&env.cfg.home_dir, name, goal, &env.cfg.cwd) {
                        Ok(path) => {
                            env.runtime.refresh_after_trust(&env.cfg);
                            let _ = porcupine_tools::capability::index_disk_skills_globally(
                                &env.cfg.home_dir,
                                Some(&env.cfg.cwd),
                                &env.cfg.trusted_projects,
                            );
                            app.push_notice(&format!(
                                "stack crafted: {} (skills reloaded)",
                                path.display()
                            ));
                        }
                        Err(e) => app.push_notice(&format!("craft-stack failed: {e}")),
                    }
                }
                _ => app.push_notice("usage: /craft-stack <name> <goal>  (or <name> | <goal>)"),
            }
        }
        "learning" => {
            let store = LearningStore::new(env.cfg.home_dir.clone());
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["show"] => match store.entries() {
                    Ok(entries) if entries.is_empty() => {
                        app.push_notice("learning: no entries yet (use /learning add <text>)")
                    }
                    Ok(entries) => {
                        let mut out = format!("learning ({} entries):\n", entries.len());
                        for e in entries.iter().take(20) {
                            out.push_str(&format!("  - {}\n", e.render()));
                        }
                        if entries.len() > 20 {
                            out.push_str(&format!("  … {} more\n", entries.len() - 20));
                        }
                        app.push_notice(out.trim_end());
                    }
                    Err(e) => app.push_notice(&format!("learning read failed: {e}")),
                },
                ["add", rest @ ..] if !rest.is_empty() => {
                    let text = rest.join(" ");
                    let key: String = text
                        .chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
                        .take(24)
                        .collect();
                    match store.append("general", &key, &text) {
                        Ok(entry) => app.push_notice(&format!("learning: {}", entry.render())),
                        Err(e) => app.push_notice(&format!("learning add failed: {e}")),
                    }
                }
                ["distill"] => {
                    app.push_notice("learning: distilling durable lessons from this session…");
                    let report = env.runtime.distill_learnings().await;
                    if report.added == 0 {
                        app.push_notice("learning: no new durable lessons found in this session");
                    } else {
                        env.runtime.reload_resources(&env.cfg);
                        let mut out = format!("learning: distilled {} durable item(s):\n", report.added);
                        for item in &report.items {
                            out.push_str(&format!("  + {item}\n"));
                        }
                        app.push_notice(out.trim_end());
                    }
                }
                ["search", rest @ ..] if !rest.is_empty() => {
                    match store.search(&rest.join(" ")) {
                        Ok(entries) if entries.is_empty() => app.push_notice("no learning entries matched"),
                        Ok(entries) => {
                            let mut out = format!("learning ({} matches):\n", entries.len());
                            for e in entries.iter().take(15) {
                                out.push_str(&format!("  - {}\n", e.render()));
                            }
                            app.push_notice(out.trim_end());
                        }
                        Err(e) => app.push_notice(&format!("learning search failed: {e}")),
                    }
                }
                ["clear"] => match store.clear() {
                    Ok(()) => app.push_notice("learning cleared"),
                    Err(e) => app.push_notice(&format!("learning clear failed: {e}")),
                },
                _ => app.push_notice("usage: /learning [show | add <text> | search <query> | clear]"),
            }
        }
        "email" => {
            let email = env.bridges.email();
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["status"] => app.push_notice(&format!("email: {}", email.status().detail)),
                ["list"] => match email.list_messages(Some(10)).await {
                    Ok(msgs) if msgs.is_empty() => app.push_notice("email: no messages"),
                    Ok(msgs) => {
                        let mut out = format!("email ({}):\n", msgs.len());
                        for m in msgs.iter().take(10) {
                            let first = m.text.lines().next().unwrap_or("");
                            out.push_str(&format!("  {} — {}\n", m.sender, first));
                        }
                        app.push_notice(out.trim_end());
                    }
                    Err(e) => app.push_notice(&format!("email list failed: {e}")),
                },
                ["send", to, rest @ ..] if !rest.is_empty() => {
                    let text = rest.join(" ");
                    let (subject, body) = match text.split_once('|') {
                        Some((s, b)) => (s.trim().to_string(), b.trim().to_string()),
                        None => (text.chars().take(60).collect::<String>(), text.clone()),
                    };
                    match email.send_email(to, &subject, &body).await {
                        Ok(id) => app.push_notice(&format!("email sent to {to}: {id}")),
                        Err(e) => app.push_notice(&format!("email failed: {e}")),
                    }
                }
                _ => app.push_notice("usage: /email [status | list | send <to> <subject> | <body>]"),
            }
        }
        "x" => {
            let bridge = env.bridges.x();
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["status"] => app.push_notice(&format!("x: {}", bridge.status().detail)),
                ["post", rest @ ..] if !rest.is_empty() => {
                    match bridge.post_tweet(&rest.join(" ")).await {
                        Ok(id) => app.push_notice(&format!("x: posted {id}")),
                        Err(e) => app.push_notice(&format!("x post failed: {e}")),
                    }
                }
                ["distill"] => {
                    app.push_notice("learning: distilling durable lessons from this session…");
                    let report = env.runtime.distill_learnings().await;
                    if report.added == 0 {
                        app.push_notice("learning: no new durable lessons found in this session");
                    } else {
                        env.runtime.reload_resources(&env.cfg);
                        let mut out = format!("learning: distilled {} durable item(s):\n", report.added);
                        for item in &report.items {
                            out.push_str(&format!("  + {item}\n"));
                        }
                        app.push_notice(out.trim_end());
                    }
                }
                ["search", rest @ ..] if !rest.is_empty() => {
                    match bridge.search(&rest.join(" ")).await {
                        Ok(posts) if posts.is_empty() => app.push_notice("x: no posts matched"),
                        Ok(posts) => {
                            let mut out = format!("x ({}):\n", posts.len());
                            for p in posts.iter().take(10) {
                                out.push_str(&format!("  {} — {}\n", p.id, p.text.replace('\n', " ")));
                            }
                            app.push_notice(out.trim_end());
                        }
                        Err(e) => app.push_notice(&format!("x search failed: {e}")),
                    }
                }
                _ => app.push_notice("usage: /x [status | post <text> | search <query>]"),
            }
        }
        "voice" => {
            let voice = env.bridges.voice();
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["status"] => {
                    app.push_notice(&format!("voice: {}", voice.status().detail))
                }
                ["speak", rest @ ..] if !rest.is_empty() => {
                    match voice.speak_text(&rest.join(" ")).await {
                        Ok(ack) => app.push_notice(&format!("voice: spoken ({ack})")),
                        Err(e) => app.push_notice(&format!("voice speak failed: {e}")),
                    }
                }
                ["transcribe", path] => match voice.transcribe_file(path).await {
                    Ok(text) => app.push_notice(&format!("voice: {}", text.trim())),
                    Err(e) => app.push_notice(&format!("voice transcribe failed: {e}")),
                },
                _ => app.push_notice("usage: /voice [status | speak <text> | transcribe <path>]"),
            }
        }
        "bridges" => {
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                ["send", name, target, rest @ ..] if !rest.is_empty() => {
                    match env
                        .bridges
                        .send(name, target, &rest.join(" "))
                        .await
                    {
                        Ok(ack) => app.push_notice(&format!("bridges: sent via {name} ({ack})")),
                        Err(e) => app.push_notice(&format!("bridges send failed: {e}")),
                    }
                }
                ["poll", name] => match env.bridges.poll(name).await {
                    Ok(msgs) if msgs.is_empty() => app.push_notice(&format!("{name}: no new messages")),
                    Ok(msgs) => {
                        let mut out = format!("{name} ({}):\n", msgs.len());
                        for m in msgs.iter().take(10) {
                            out.push_str(&format!("  {} — {}\n", m.sender, m.text.lines().next().unwrap_or("")));
                        }
                        app.push_notice(out.trim_end());
                    }
                    Err(e) => app.push_notice(&format!("{name} poll failed: {e}")),
                },
                _ => {
                    let mut out = String::from("bridges (config: settings.json bridges.*; master bridges.enabled):\n");
                    for s in env.bridges.statuses() {
                        out.push_str(&format!(
                            "  {} {}· {}\n",
                            s.name,
                            if s.configured { "configured" } else { "unconfigured" },
                            s.detail
                        ));
                    }
                    out.push_str("  usage: /bridges [send <name> <target> <text> | poll <name>]");
                    app.push_notice(out.trim_end());
                }
            }
        }
        "extensions" => {
            if env.extensions.is_disabled() {
                app.push_notice(
                    "extensions disabled (set extensions.enabled = true in settings.json)",
                );
            } else {
                let list = env.extensions.list();
                if list.is_empty() {
                    app.push_notice("no extensions loaded (place manifests in $PORCUPINE_RS_HOME/extensions/<name>/extension.json)");
                } else {
                    let mut out = format!("extensions ({}):\n", list.len());
                    for e in &list {
                        out.push_str(&format!(
                            "  {} v{} · {} · tools {} · hooks {} · commands {}\n",
                            e.name,
                            e.version,
                            if e.description.is_empty() { "-" } else { &e.description },
                            e.tools.len(),
                            e.hooks.len(),
                            e.commands.len()
                        ));
                    }
                    app.push_notice(out.trim_end());
                }
                for err in env.extensions.errors() {
                    app.push_notice(&format!("extension error: {err}"));
                }
                let cmds: Vec<String> = env
                    .extensions
                    .commands()
                    .iter()
                    .map(|c| format!("/{}", c.qualified_name()))
                    .collect();
                if !cmds.is_empty() {
                    app.push_notice(&format!("extension commands: {}", cmds.join(" ")));
                }
            }
        }
        "undo" => match &env.snapshots {
            Some(manager) => match manager.undo() {
                Ok(res) => {
                    if res.applied.is_some() {
                        app.push_notice(&format!(
                            "undo: restored '{}' ({} file(s) changed)",
                            res.label, res.files_changed
                        ));
                        refresh_choices(env, app).await;
                    } else {
                        app.push_notice(&format!("undo: {}", res.label));
                    }
                }
                Err(e) => app.push_notice(&format!("undo failed: {e}")),
            },
            None => app.push_notice(
                "snapshots disabled (settings.json snapshots_enabled=false or unavailable)",
            ),
        },
        "redo" => match &env.snapshots {
            Some(manager) => match manager.redo() {
                Ok(res) => {
                    if res.applied.is_some() {
                        app.push_notice(&format!(
                            "redo: applied '{}' ({} file(s) changed)",
                            res.label, res.files_changed
                        ));
                    } else {
                        app.push_notice(&format!("redo: {}", res.label));
                    }
                }
                Err(e) => app.push_notice(&format!("redo failed: {e}")),
            },
            None => app.push_notice(
                "snapshots disabled (settings.json snapshots_enabled=false or unavailable)",
            ),
        },
        "rewind" => {
            let trimmed = args.trim();
            let list: Vec<RewindCheckpoint> = env
                .checkpoints
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if list.is_empty() {
                app.push_notice("rewind: no turn checkpoints recorded yet in this session");
            } else if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
                let mut out = format!("rewind checkpoints ({} turns):\n", list.len());
                for cp in &list {
                    let snap_tag = cp
                        .snapshot_id
                        .as_ref()
                        .map(|s| format!("snap {}", s.short()))
                        .unwrap_or_else(|| "chat-only".to_string());
                    out.push_str(&format!(
                        "  #{} [{}] \"{}\"\n",
                        cp.turn, snap_tag, cp.preview
                    ));
                }
                out.push_str("usage: /rewind <turn#> (restores both conversation and disk files)");
                app.push_notice(&out);
            } else {
                let num_str = trimmed.trim_start_matches('#');
                match num_str.parse::<usize>() {
                    Ok(turn_num) => {
                        if let Some(pos) = list.iter().position(|c| c.turn == turn_num) {
                            let cp = list[pos].clone();
                            let mut disk_note = "chat only".to_string();
                            if let (Some(manager), Some(snap_id)) = (&env.snapshots, &cp.snapshot_id)
                            {
                                match manager.restore_to(snap_id) {
                                    Ok(res) => {
                                        disk_note = format!("{} file(s) restored", res.files_changed);
                                    }
                                    Err(e) => {
                                        app.push_notice(&format!(
                                            "rewind aborted: disk restore failed ({e}); chat and files left unchanged"
                                        ));
                                        return None;
                                    }
                                }
                            }
                            if let (Some(store), Some(head_id)) = (&env.store, cp.head_entry_id) {
                                let _ = store.set_head(&env.session_id, head_id);
                            }
                            env.runtime.rewind_messages_to(cp.msg_count);
                            app.load_history(&env.runtime.messages());
                            env.checkpoints
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .truncate(pos);
                            app.push_notice(&format!(
                                "rewind: restored before turn #{} (\"{}\") — {} (use /redo to undo disk restore)",
                                cp.turn, cp.preview, disk_note
                            ));
                        } else {
                            app.push_notice(&format!(
                                "rewind: turn #{turn_num} not found (run /rewind to list)"
                            ));
                        }
                    }
                    Err(_) => app.push_notice("usage: /rewind [list | <turn#>]"),
                }
            }
        }
        "trigger" | "triggers" => {
            let store = porcupine_server::TriggerStore::new(&env.cfg.home_dir);
            let parts: Vec<&str> = args.split_whitespace().collect();
            match parts.as_slice() {
                [] | ["list"] => {
                    let list = store.load();
                    if list.is_empty() {
                        app.push_notice(
                            "triggers: none configured.\n\
                             usage:\n\
                             - /trigger add file <name> <path> [note]\n\
                             - /trigger add cmd <name> <shell command>\n\
                             - /trigger add mcp <name> <server> <tool> [note]\n\
                             - /trigger test [id|name] · /trigger remove <id|name>",
                        );
                    } else {
                        let mut out = format!("triggers ({}):\n", list.len());
                        for t in &list {
                            let status = if t.enabled { "on" } else { "off" };
                            out.push_str(&format!(
                                "  {} {} [{}] {} · every {}s · fired {}x\n",
                                t.id,
                                t.name,
                                status,
                                t.kind.label(),
                                t.interval_secs,
                                t.fire_count
                            ));
                        }
                        app.push_notice(out.trim_end());
                    }
                }
                ["add", "file", name, path, rest @ ..] => {
                    match store.add(
                        (*name).to_string(),
                        porcupine_server::TriggerKind::FileWatch {
                            path: (*path).to_string(),
                        },
                        300,
                        rest.join(" "),
                    ) {
                        Ok(rec) => app.push_notice(&format!(
                            "trigger added: {} ({}) watching `{path}`",
                            rec.id, rec.name
                        )),
                        Err(e) => app.push_notice(&format!("trigger add failed: {e}")),
                    }
                }
                ["add", "cmd", name, rest @ ..] if !rest.is_empty() => {
                    let cmd = rest.join(" ");
                    match store.add(
                        (*name).to_string(),
                        porcupine_server::TriggerKind::CmdWatch {
                            command: cmd.clone(),
                        },
                        300,
                        String::new(),
                    ) {
                        Ok(rec) => app.push_notice(&format!(
                            "trigger added: {} ({}) watching `{cmd}`",
                            rec.id, rec.name
                        )),
                        Err(e) => app.push_notice(&format!("trigger add failed: {e}")),
                    }
                }
                ["add", "mcp", name, server, tool, rest @ ..] => {
                    match store.add(
                        (*name).to_string(),
                        porcupine_server::TriggerKind::McpPoll {
                            server: (*server).to_string(),
                            tool: (*tool).to_string(),
                            arguments: serde_json::json!({}),
                        },
                        300,
                        rest.join(" "),
                    ) {
                        Ok(rec) => app.push_notice(&format!(
                            "trigger added: {} ({}) polling `{server}/{tool}`",
                            rec.id, rec.name
                        )),
                        Err(e) => app.push_notice(&format!("trigger add failed: {e}")),
                    }
                }
                ["remove" | "rm" | "delete", id] => match store.remove(id) {
                    Ok(true) => app.push_notice(&format!("trigger removed: {id}")),
                    Ok(false) => app.push_notice(&format!("trigger not found: {id}")),
                    Err(e) => app.push_notice(&format!("trigger remove failed: {e}")),
                },
                ["test", rest @ ..] => {
                    let target = rest.first().copied();
                    let fired = store.evaluate_due(None, target, true).await;
                    if fired.is_empty() {
                        app.push_notice("trigger test: no changes detected (or baseline recorded)");
                    } else {
                        for ev in fired {
                            app.push_notice(&format!(
                                "trigger fired [{}]: {}",
                                ev.trigger_name, ev.summary
                            ));
                        }
                    }
                }
                _ => app.push_notice(
                    "usage: /trigger list · /trigger add file|cmd|mcp ... · /trigger test [id] · /trigger remove <id>",
                ),
            }
        }
        "diff" => match &env.snapshots {
            Some(manager) => match manager.session_diff() {
                Ok(diff) => {
                    if diff.files_changed == 0 && diff.unified_diff.trim().is_empty() {
                        app.push_notice("diff: workspace is clean (no changes since baseline)");
                    } else {
                        app.push_notice(&format!(
                            "diff: {} file(s) · +{} -{}",
                            diff.files_changed, diff.insertions, diff.deletions
                        ));
                        if !diff.unified_diff.trim().is_empty() {
                            app.push_diff(&diff.unified_diff);
                        }
                    }
                }
                Err(e) => app.push_notice(&format!("diff failed: {e}")),
            },
            None => app.push_notice(
                "snapshots disabled (settings.json snapshots_enabled=false or unavailable)",
            ),
        },
        "lsp" => {
            let statuses = env.lsp.statuses().await;
            if statuses.is_empty() {
                app.push_notice("lsp: disabled (settings.json lsp.enabled=false)");
            } else {
                let mut out = String::from("lsp servers:\n");
                for s in &statuses {
                    out.push_str(&format!(
                        "  {} {} · {} · {}\n",
                        s.language,
                        s.server,
                        if s.running { "running" } else { "idle" },
                        s.detail
                    ));
                }
                app.push_notice(out.trim_end());
            }
        }
        other => {
            let extension_command = env
                .extensions
                .commands()
                .into_iter()
                .find(|c| c.name == other || c.qualified_name() == other);
            if let Some(cmd) = extension_command {
                match env.extensions.run_command(&cmd.qualified_name(), args).await {
                    Ok(out) => app.push_notice(out.trim_end()),
                    Err(e) => app.push_notice(&format!("extension command /{other} failed: {e}")),
                }
            } else {
                app.push_notice(&format!("unknown command /{other} (try /help)"));
            }
        }
    }
    None
}

async fn run_tui(cli: &Cli) -> Result<()> {
    spawn_ensure_local_searxng();
    let (ask_tx, mut ask_rx) = mpsc::unbounded_channel::<AskUiEvent>();
    let ask_callback: Arc<dyn AskQuestionCallback> = Arc::new(TuiAskCallback { tx: ask_tx });
    let mut env = init_env_with(cli, cli.continue_session, true, Some(ask_callback)).await?;
    let mut options = build_tui_options(&env.cfg, &env.model, &env.runtime);
    if env
        .resolver
        .resolve(env.model.provider.as_str())
        .await
        .is_none()
    {
        options.startup_summary = format!(
            "{} · run /login {} <api-key>",
            options.startup_summary,
            env.model.provider.as_str()
        );
    }
    let mut app = TuiApp::new(options);
    env.runtime.set_llm_auto_gate(true);
    app.set_context_window(env.model.context_window);
    app.set_plan(env.runtime.plan());
    app.set_subagents(env.runtime.subagents());
    app.set_usage(
        env.runtime.usage(),
        env.runtime.last_prompt_tokens(),
        env.model.context_window,
        env.runtime.cost_usd(),
    );
    // Apply the persisted theme; the CLI flag takes precedence.
    if let Some(theme_name) = cli.theme.clone().or_else(|| env.cfg.theme.clone()) {
        if !porcupine_tui::theme::set_theme(&theme_name) {
            app.push_notice(&format!(
                "unknown theme '{theme_name}'; using the default theme"
            ));
        }
    }
    refresh_choices(&env, &mut app).await;
    sync_model_thinking(&mut env, &mut app);
    app.set_sidebar_tasks(collect_sidebar_tasks(&env));
    app.set_thinking_expanded(!env.cfg.collapse_thinking);
    app.set_collapse_thinking(env.cfg.collapse_thinking);
    app.set_sandbox_enabled(env.cfg.sandbox);
    app.set_subagent_model(env.cfg.subagent_model.clone());
    app.set_subagent_limit(env.cfg.subagent_concurrency);
    app.set_subagent_thinking(env.cfg.subagent_thinking.map(|t| t.as_str().to_string()));
    env.runtime.set_subagent_thinking(env.cfg.subagent_thinking);
    let indexed = if is_broad_directory(&env.cfg.cwd) {
        0
    } else {
        app.rescan_workspace_files(&env.cfg.cwd)
    };
    tracing::debug!(files = indexed, "workspace @file index ready");
    for status in env.mcp.statuses() {
        if let Some(error) = status.error.as_deref() {
            app.push_notice(&format!(
                "MCP server '{}' unavailable: {error}",
                status.name
            ));
        }
    }
    if env.runtime.workspace_context_skipped() {
        app.push_notice("workspace AGENTS.md skipped: workspace is not trusted (run /trust)");
    }
    sync_session_archive(&env);
    // Start bridge polling for configured bridges (no-op when none configured).
    let (bridge_tx, mut bridge_rx) =
        mpsc::unbounded_channel::<porcupine_server::bridges::BridgeInbound>();
    let bridge_handles = env.bridges.start_polling(bridge_tx);
    if !env.extensions.is_empty() {
        let extensions = env.extensions.clone();
        let ctx = serde_json::json!({
            "session_id": env.session_id.clone(),
            "cwd": env.cfg.cwd.to_string_lossy().to_string(),
        });
        tokio::spawn(async move {
            for outcome in extensions.run_hook("on_session_start", &ctx).await {
                if !outcome.ok {
                    tracing::warn!(
                        "extension hook {} failed: {:?}",
                        outcome.hook,
                        outcome.error
                    );
                }
            }
        });
    }
    let mut events_rx = env.runtime.subscribe();
    let mut terminal = TuiTerminal::enter_auto(cli.alt, cli.inline)?;
    let mut input_rx = spawn_input_reader();
    let (turn_tx, mut turn_rx) = mpsc::unbounded_channel::<std::result::Result<(), String>>();
    let (login_tx, mut login_rx) = mpsc::unbounded_channel::<LoginUiEvent>();
    let (catalog_tx, mut catalog_rx) = mpsc::unbounded_channel::<ModelCatalog>();
    // Non-blocking background model & reasoning-mode auto-sync (startup if
    // cache is older than 6h, plus periodic 6h refresh). Zero cold-start cost.
    let catalog_sync_handle = {
        let cache_dir = env.cfg.home_dir.join("catalog");
        let custom_dir = env.cfg.model_catalog_dir.clone();
        let tx = catalog_tx.clone();
        let disabled = std::env::var("PORCUPINE_OFFLINE").is_ok()
            || std::env::var("PORCUPINE_NO_AUTO_REFRESH").is_ok();
        tokio::spawn(async move {
            if disabled {
                return;
            }
            let mut interval = tokio::time::interval(porcupine_ai::catalog::DEFAULT_REFRESH_TTL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                interval.tick().await;
                if let Ok(Some(count)) = ModelCatalog::refresh_if_stale(
                    &cache_dir,
                    porcupine_ai::catalog::DEFAULT_REFRESH_TTL,
                )
                .await
                {
                    if count > 0 {
                        if let Ok(reloaded) =
                            ModelCatalog::load_with_cache(custom_dir.as_deref(), Some(&cache_dir))
                        {
                            let _ = tx.send(reloaded);
                        }
                    }
                }
            }
        })
    };
    // Adaptive frame budget: 33 ms (~30 FPS) on macOS Terminal.app so we never
    // saturate its CPU-bound CoreText renderer, 8.33 ms (120 FPS) on GPU
    // terminals (Ghostty, iTerm2, Kitty, WezTerm, Alacritty). 0.0% idle CPU.
    let frame_budget = porcupine_tui::terminal::recommended_frame_budget();
    let mut tick = tokio::time::interval(Duration::from_millis(66));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = true;
    let mut last_draw = tokio::time::Instant::now()
        .checked_sub(frame_budget)
        .unwrap_or_else(tokio::time::Instant::now);

    enum LoopEvent {
        Agent(std::result::Result<porcupine_core::AgentEvent, broadcast::error::RecvError>),
        Turn(Option<std::result::Result<(), String>>),
        Input(Option<crossterm::event::Event>),
        Login(Option<LoginUiEvent>),
        Ask(Option<AskUiEvent>),
        Inbound(Option<porcupine_server::bridges::BridgeInbound>),
        CatalogSynced(Option<ModelCatalog>),
        Tick,
        FrameFlush,
    }
    let mut pending_ask: Option<(String, tokio::sync::oneshot::Sender<String>)> = None;
    let mut stashed_input: Option<crossterm::event::Event> = None;
    // Serialises runtime turns across the composer, skill expansion and bridge inbound.
    let turn_slot: Arc<tokio::sync::Mutex<()>> = Arc::new(tokio::sync::Mutex::new(()));

    let apply_agent_event =
        |ev: porcupine_core::AgentEvent, env: &SessionEnv, app: &mut TuiApp| {
            // Note: `app.handle_agent_event` below updates cumulative `usage`
            // and `cost_usd` while keeping `context_tokens` pinned to the latest
            // single-request prompt size (not the cumulative session sum).
            if let porcupine_core::AgentEvent::PlanUpdated { plan } = &ev {
                app.set_plan(Some(plan.clone()));
            }
            if let porcupine_core::AgentEvent::SubagentUpdated { run } = &ev {
                let mut runs = app.subagents().to_vec();
                if let Some(existing) = runs.iter_mut().find(|r| r.id == run.id) {
                    *existing = run.clone();
                } else {
                    runs.push(run.clone());
                }
                app.set_subagents(runs);
            }
            if let porcupine_core::AgentEvent::SubagentsUpdated { runs } = &ev {
                app.set_subagents(runs.clone());
            }
            if matches!(
                ev,
                porcupine_core::AgentEvent::ToolStarted { .. }
                    | porcupine_core::AgentEvent::ToolFinished { .. }
                    | porcupine_core::AgentEvent::TurnFinished { .. }
            ) {
                app.set_sidebar_tasks(collect_sidebar_tasks(env));
            }
            if !env.extensions.is_empty() {
                let hook: Option<(&'static str, serde_json::Value)> = match &ev {
                    porcupine_core::AgentEvent::ToolStarted {
                        name,
                        arguments_preview,
                        ..
                    } => Some((
                        "on_before_tool",
                        serde_json::json!({
                            "tool": name,
                            "arguments_preview": arguments_preview,
                        }),
                    )),
                    porcupine_core::AgentEvent::ToolFinished {
                        name,
                        is_error,
                        duration_ms,
                        ..
                    } => Some((
                        "on_after_tool",
                        serde_json::json!({
                            "tool": name,
                            "is_error": *is_error,
                            "duration_ms": *duration_ms,
                        }),
                    )),
                    porcupine_core::AgentEvent::TurnFinished {
                        text, stop_reason, ..
                    } => Some((
                        "on_turn_end",
                        serde_json::json!({
                            "text": text.chars().take(400).collect::<String>(),
                            "stop_reason": stop_reason,
                        }),
                    )),
                    _ => None,
                };
                if let Some((hook_name, context)) = hook {
                    let extensions = env.extensions.clone();
                    tokio::spawn(async move {
                        for outcome in extensions.run_hook(hook_name, &context).await {
                            if !outcome.ok {
                                tracing::warn!(
                                    "extension hook {} failed: {:?}",
                                    outcome.hook,
                                    outcome.error
                                );
                            }
                        }
                    });
                }
            }
            app.handle_agent_event(ev);
        };

    'main: loop {
        let now = tokio::time::Instant::now();
        let scroll_active = app.is_scroll_animating();
        if (dirty || scroll_active) && now.duration_since(last_draw) >= frame_budget {
            let dt_secs = now.duration_since(last_draw).as_secs_f64();
            // Drain any already-queued trackpad/mouse/resize events before
            // drawing so fast macOS scroll bursts coalesce into 1 crisp frame
            // with zero rubber-band lag (stash any key/paste for immediate
            // handling right after the frame).
            if stashed_input.is_none() {
                for _ in 0..64 {
                    match input_rx.try_recv() {
                        Ok(crossterm::event::Event::Mouse(mouse)) => {
                            if app.handle_mouse(mouse) {
                                dirty = true;
                            }
                        }
                        Ok(crossterm::event::Event::Resize(_, _)) => {
                            dirty = true;
                        }
                        Ok(other) => {
                            stashed_input = Some(other);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            }
            // Drain any already-queued streaming deltas before drawing so
            // bursts coalesce into the freshest frame with zero queue lag.
            for _ in 0..64 {
                match events_rx.try_recv() {
                    Ok(ev) => {
                        apply_agent_event(ev, &env, &mut app);
                        dirty = true;
                    }
                    Err(_) => break,
                }
            }
            if app.step_scroll(dt_secs) {
                dirty = true;
            }
            if dirty {
                terminal.draw(&app)?;
                app.commit_scroll_pin();
                dirty = false;
            }
            last_draw = tokio::time::Instant::now();
        }
        let animate = app.needs_animation_tick();
        let wait_frame = dirty || app.is_scroll_animating();
        let next_frame_at = last_draw + frame_budget;
        let loop_event = if let Some(ev) = stashed_input.take() {
            LoopEvent::Input(Some(ev))
        } else {
            tokio::select! {
                biased;
                input = input_rx.recv() => LoopEvent::Input(input),
                ev = events_rx.recv() => LoopEvent::Agent(ev),
                res = turn_rx.recv() => LoopEvent::Turn(res),
                login = login_rx.recv() => LoopEvent::Login(login),
                ask = ask_rx.recv() => LoopEvent::Ask(ask),
                msg = bridge_rx.recv() => LoopEvent::Inbound(msg),
                cat = catalog_rx.recv() => LoopEvent::CatalogSynced(cat),
                _ = tokio::time::sleep_until(next_frame_at), if wait_frame => LoopEvent::FrameFlush,
                _ = tick.tick(), if animate => LoopEvent::Tick,
            }
        };
        match loop_event {
            LoopEvent::Agent(ev) => match ev {
                Ok(ev) => {
                    apply_agent_event(ev, &env, &mut app);
                    dirty = true;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => {}
            },
            LoopEvent::Turn(res) => {
                if res.is_some() {
                    app.set_working(false);
                    sync_session_archive(&env);
                    dirty = true;
                }
            }
            LoopEvent::Inbound(msg) => {
                if let Some(msg) = msg {
                    app.push_notice(&format!("[{}] {}: {}", msg.bridge, msg.sender, msg.text));
                    capture_turn_snapshot(&env, "bridge turn");
                    let bctx = BridgeCmdContext {
                        rt: env.runtime.clone(),
                        bridges: env.bridges.clone(),
                        tasks: env.tasks.clone(),
                        proactivity: env.proactivity.clone(),
                        snapshots: env.snapshots.clone(),
                        catalog: env.catalog.clone(),
                        home_dir: env.cfg.home_dir.clone(),
                        cwd: env.cfg.cwd.clone(),
                        slot: turn_slot.clone(),
                    };
                    dispatch_bridge_inbound(msg, bctx);
                    dirty = true;
                }
            }
            LoopEvent::Ask(event) => {
                if let Some(ask) = event {
                    // A replaced question's callback resolves as cancelled when
                    // its oneshot sender is dropped.
                    pending_ask = Some((ask.id.clone(), ask.reply));
                    app.open_ask_question(
                        ask.id,
                        ask.request.question,
                        ask.request.options,
                        ask.request.allow_free_text,
                    );
                    dirty = true;
                }
            }
            LoopEvent::Login(event) => match event {
                Some(LoginUiEvent::Notice(text)) => {
                    app.push_notice(&text);
                    dirty = true;
                }
                Some(LoginUiEvent::Done { provider, result }) => {
                    match result {
                        Ok(message) => {
                            app.push_notice(&message);
                            if let Err(e) =
                                rebind_runtime(&mut env, &mut app, &mut events_rx, None, None).await
                            {
                                app.push_notice(&format!(
                                    "logged in, but runtime rebuild failed: {e}"
                                ));
                            }
                            refresh_choices(&env, &mut app).await;
                        }
                        Err(error) => {
                            app.push_notice(&format!("login to {provider} failed: {error}"));
                        }
                    }
                    dirty = true;
                }
                None => {}
            },
            LoopEvent::Input(input) => {
                let Some(input_ev) = input else {
                    break 'main;
                };
                let (intents, changed) = match input_ev {
                    crossterm::event::Event::Key(key) => (app.handle_key(key), true),
                    crossterm::event::Event::Mouse(mouse) => {
                        (Vec::new(), app.handle_mouse(mouse))
                    }
                    crossterm::event::Event::Paste(text) => {
                        app.handle_paste(&text);
                        (Vec::new(), true)
                    }
                    crossterm::event::Event::Resize(_, _) => (Vec::new(), true),
                    _ => (Vec::new(), false),
                };
                if changed {
                    dirty = true;
                }
                for intent in intents {
                    match intent {
                        TuiIntent::FollowUp(text) => {
                            let text_trim = text.trim();
                            if !text_trim.is_empty() {
                                env.runtime.follow_up(text_trim);
                            }
                        }
                        TuiIntent::PopFollowUp => {
                            let _ = env.runtime.pop_last_follow_up();
                        }
                        TuiIntent::ClearFollowUps => {
                            env.runtime.clear_follow_ups();
                        }
                        TuiIntent::Steer(text) => {
                            let text_trim = text.trim();
                            if !text_trim.is_empty() {
                                env.runtime.steer(text_trim);
                            }
                        }
                        TuiIntent::Submit(text) => {
                            let text_trim = text.trim().to_string();
                            if text_trim.is_empty() {
                                continue;
                            }
                            // Inline shell execution: `!!cmd` runs locally only; `!cmd`
                            // also attaches the output as context for the next LLM turn.
                            if let Some(rest) = text_trim.strip_prefix('!') {
                                let (local_only, cmd) = if let Some(c) = rest.strip_prefix('!') {
                                    (true, c.trim())
                                } else {
                                    (false, rest.trim())
                                };
                                if !cmd.is_empty() {
                                    let cwd = env.cfg.cwd.clone();
                                    let cmd_owned = cmd.to_string();
                                    let out = tokio::task::spawn_blocking(move || {
                                        std::process::Command::new("sh")
                                            .arg("-c")
                                            .arg(&cmd_owned)
                                            .current_dir(&cwd)
                                            .output()
                                    })
                                    .await;
                                    match out {
                                        Ok(Ok(res)) => {
                                            let code = res.status.code().unwrap_or(-1);
                                            let stdout =
                                                String::from_utf8_lossy(&res.stdout).to_string();
                                            let stderr =
                                                String::from_utf8_lossy(&res.stderr).to_string();
                                            let mut combined = String::new();
                                            if !stdout.trim().is_empty() {
                                                combined.push_str(stdout.trim_end());
                                            }
                                            if !stderr.trim().is_empty() {
                                                if !combined.is_empty() {
                                                    combined.push('\n');
                                                }
                                                combined.push_str(stderr.trim_end());
                                            }
                                            let preview: String =
                                                combined.chars().take(4_000).collect();
                                            let header = format!(
                                                "$ {cmd} (exit {code}){}",
                                                if local_only { " [local]" } else { "" }
                                            );
                                            if preview.is_empty() {
                                                app.push_notice(&header);
                                            } else {
                                                app.push_notice(&format!("{header}\n{preview}"));
                                            }
                                            if !local_only {
                                                env.runtime.steer(format!(
                                                    "Inline shell command `{cmd}` (exit {code}):\n{preview}"
                                                ));
                                            }
                                        }
                                        Ok(Err(e)) => {
                                            app.push_notice(&format!("!{cmd} failed: {e}"));
                                        }
                                        Err(e) => {
                                            app.push_notice(&format!("!{cmd} join error: {e}"));
                                        }
                                    }
                                    dirty = true;
                                    continue;
                                }
                            }
                            if turn_slot.try_lock().is_err() {
                                env.runtime.follow_up(text_trim);
                                continue;
                            }
                            let snap = env.snapshots.clone();
                            let rt = env.runtime.clone();
                            let tx = turn_tx.clone();
                            let slot = turn_slot.clone();
                            let checkpoints = env.checkpoints.clone();
                            let store_for_cp = env.store.clone();
                            let sid_for_cp = env.session_id.clone();
                            let preview_text: String =
                                text_trim.chars().take(48).collect::<String>().replace('\n', " ");
                            tokio::spawn(async move {
                                let _guard = slot.lock().await;
                                let msg_count = rt.message_count();
                                let head_entry_id = store_for_cp
                                    .as_ref()
                                    .and_then(|s| s.head(&sid_for_cp).ok().flatten());
                                let snap_id = if let Some(manager) = snap {
                                    tokio::task::spawn_blocking(move || match manager.capture("turn")
                                    {
                                        Ok(id) => Some(id),
                                        Err(e) => {
                                            tracing::warn!("snapshot capture failed: {e}");
                                            None
                                        }
                                    })
                                    .await
                                    .ok()
                                    .flatten()
                                } else {
                                    None
                                };
                                {
                                    let mut cps =
                                        checkpoints.lock().unwrap_or_else(|e| e.into_inner());
                                    let turn = cps.len() + 1;
                                    cps.push(RewindCheckpoint {
                                        turn,
                                        preview: preview_text,
                                        msg_count,
                                        head_entry_id,
                                        snapshot_id: snap_id,
                                    });
                                }
                                let res = rt
                                    .run_turn(&text_trim)
                                    .await
                                    .map(|_| ())
                                    .map_err(|e| e.to_string());
                                let _ = tx.send(res);
                            });
                        }
                        TuiIntent::Slash { name, args } => {
                            if let Some(skill_name) = name.strip_prefix("skill:") {
                                let input = if args.trim().is_empty() {
                                    format!("/skill:{skill_name}")
                                } else {
                                    format!("/skill:{skill_name} {}", args.trim())
                                };
                                match env.runtime.expand_skill_prompt(&input) {
                                    Some(expanded) => {
                                        capture_turn_snapshot(&env, "skill turn");
                                        let rt = env.runtime.clone();
                                        let tx = turn_tx.clone();
                                        let slot = turn_slot.clone();
                                        tokio::spawn(async move {
                                            let _guard = slot.lock().await;
                                            let res = rt
                                                .run_turn(&expanded)
                                                .await
                                                .map(|_| ())
                                                .map_err(|e| e.to_string());
                                            let _ = tx.send(res);
                                        });
                                    }
                                    None => app.push_notice(&format!(
                                        "unknown skill '{skill_name}' (no SKILL.md by that name)"
                                    )),
                                }
                            } else if let Some(true) =
                                handle_slash(&mut env, &mut app, &mut events_rx, &name, &args).await
                            {
                                break 'main;
                            } else if matches!(name.as_str(), "task" | "cron" | "remind") {
                                app.set_sidebar_tasks(collect_sidebar_tasks(&env));
                            }
                            sync_session_archive(&env);
                            dirty = true;
                        }
                        TuiIntent::SetTheme(name) => {
                            if porcupine_tui::theme::set_theme(&name) {
                                env.cfg.theme = Some(name.clone());
                                if let Err(e) = env.cfg.save() {
                                    app.push_notice(&format!("theme set, but saving failed: {e}"));
                                } else {
                                    app.push_notice(&format!("theme: {name} (saved)"));
                                }
                            } else {
                                app.push_notice(&format!("unknown theme '{name}'"));
                            }
                            dirty = true;
                        }
                        TuiIntent::SetModel { provider, model } => {
                            match env.catalog.find(Some(&provider), &model) {
                                Some(new_model) => {
                                    if env
                                        .resolver
                                        .resolve(new_model.provider.as_str())
                                        .await
                                        .is_none()
                                    {
                                        let notice = missing_model_credential_notice(
                                            &env.resolver,
                                            new_model.provider.as_str(),
                                        )
                                        .await;
                                        app.push_notice(&notice);
                                    } else {
                                        let provider_changed =
                                            new_model.provider != env.model.provider;
                                        env.cfg.default_provider =
                                            Some(new_model.provider.as_str().to_string());
                                        env.cfg.default_model = Some(new_model.id.clone());
                                        if provider_changed {
                                            match rebind_runtime(
                                                &mut env,
                                                &mut app,
                                                &mut events_rx,
                                                Some(new_model.clone()),
                                                None,
                                            )
                                            .await
                                            {
                                                Ok(()) => {
                                                    let _ = env.cfg.save();
                                                    app.push_notice(&format!(
                                                        "model: {}",
                                                        new_model.full_ref()
                                                    ));
                                                }
                                                Err(e) => {
                                                    let _ = env.cfg.save();
                                                    app.push_notice(&format!(
                                                        "failed to switch model: {e}"
                                                    ));
                                                }
                                            }
                                        } else {
                                            env.model = new_model.clone();
                                            env.runtime.set_model(new_model.clone());
                                            env.runtime.set_thinking_level(env.cfg.thinking_level);
                                            sync_model_thinking(&mut env, &mut app);
                                            app.set_context_window(new_model.context_window);
                                            let _ = env.cfg.save();
                                            app.push_notice(&format!(
                                                "model: {}",
                                                new_model.full_ref()
                                            ));
                                        }
                                        refresh_choices(&env, &mut app).await;
                                    }
                                }
                                None => app.push_notice(&format!(
                                    "model '{provider}/{model}' not found in the catalog"
                                )),
                            }
                            dirty = true;
                        }
                        TuiIntent::SettingChanged(change) => {
                            match &change {
                                SettingChange::Theme(name) => {
                                    porcupine_tui::theme::set_theme(name);
                                    env.cfg.theme = Some(name.clone());
                                    let _ = env.cfg.save();
                                    app.push_notice(&format!("theme: {name} (saved)"));
                                }
                                SettingChange::HudMode(label) => {
                                    if let Some(parsed) = HudMode::parse(label) {
                                        env.cfg.hud_mode = parsed;
                                        let _ = env.cfg.save();
                                        app.push_notice(&format!("hud: {label} (saved)"));
                                    }
                                }
                                SettingChange::Mode(label) => {
                                    if let Some(parsed) = InteractionMode::parse(label) {
                                        env.cfg.mode = parsed;
                                        env.runtime.set_mode(parsed);
                                        app.set_mode(parsed);
                                        let _ = env.cfg.save();
                                        app.push_notice(&format!("mode: {label} (saved)"));
                                    }
                                }
                                SettingChange::Thinking(level) => {
                                    if let Some(parsed) = ThinkingLevel::parse(level) {
                                        let clamped = env.model.clamp_thinking_level(parsed);
                                        env.cfg.thinking_level = clamped;
                                        env.runtime.set_thinking_level(clamped);
                                        app.set_model(&env.model.id, clamped);
                                        app.set_thinking_level(clamped.as_str());
                                        let _ = env.cfg.save();
                                        app.push_notice(&format!(
                                            "thinking: {} (saved)",
                                            clamped.as_str()
                                        ));
                                    }
                                }
                                SettingChange::Sandbox(enabled) => {
                                    env.cfg.sandbox = *enabled;
                                    let _ = env.cfg.save();
                                    let _ = rebind_runtime(
                                        &mut env,
                                        &mut app,
                                        &mut events_rx,
                                        None,
                                        None,
                                    )
                                    .await;
                                    app.set_sandbox_enabled(*enabled);
                                    app.push_notice(&format!(
                                        "sandbox: {} (saved)",
                                        if *enabled { "on" } else { "off" }
                                    ));
                                }
                                SettingChange::CollapseThinking(collapse) => {
                                    env.cfg.collapse_thinking = *collapse;
                                    let _ = env.cfg.save();
                                    app.set_collapse_thinking(*collapse);
                                    app.set_thinking_expanded(!*collapse);
                                    app.push_notice(&format!(
                                        "collapse thinking: {} (saved)",
                                        if *collapse { "on" } else { "off" }
                                    ));
                                }
                                SettingChange::SubagentModel(choice) => {
                                    env.cfg.subagent_model = choice.clone();
                                    let _ = env.cfg.save();
                                    app.set_subagent_model(choice.clone());
                                    apply_subagent_model(
                                        &env.cfg,
                                        &env.catalog,
                                        &env.resolver,
                                        &env.runtime,
                                    )
                                    .await;
                                    match choice {
                                        Some(m) => app.push_notice(&format!(
                                            "subagent model: {m} (saved)"
                                        )),
                                        None => app.push_notice(
                                            "subagent model: not set (inherits active model)",
                                        ),
                                    }
                                }
                                SettingChange::SubagentLimit(limit) => {
                                    let clamped = (*limit).clamp(1, 32);
                                    env.cfg.subagent_concurrency = clamped;
                                    let _ = env.cfg.save();
                                    env.runtime.set_subagent_concurrency(clamped);
                                    app.set_subagent_limit(clamped);
                                    app.push_notice(&format!(
                                        "subagent limit: {clamped} (saved)"
                                    ));
                                }
                                SettingChange::SubagentThinking(choice) => {
                                    let parsed = choice
                                        .as_deref()
                                        .and_then(ThinkingLevel::parse);
                                    env.cfg.subagent_thinking = parsed;
                                    let _ = env.cfg.save();
                                    env.runtime.set_subagent_thinking(parsed);
                                    app.set_subagent_thinking(
                                        parsed.map(|t| t.as_str().to_string()),
                                    );
                                    match parsed {
                                        Some(t) => app.push_notice(&format!(
                                            "subagent thinking: {} (saved)",
                                            t.as_str()
                                        )),
                                        None => app.push_notice(
                                            "subagent thinking: inherit (follows main agent)",
                                        ),
                                    }
                                }
                            }
                            dirty = true;
                        }
                        TuiIntent::SetThinking(level) => {
                            match ThinkingLevel::parse(&level) {
                                Some(parsed) => {
                                    let clamped = env.model.clamp_thinking_level(parsed);
                                    env.cfg.thinking_level = clamped;
                                    env.runtime.set_thinking_level(clamped);
                                    app.set_model(&env.model.id, clamped);
                                    app.set_thinking_level(clamped.as_str());
                                    let _ = env.cfg.save();
                                    if clamped != parsed {
                                        app.push_notice(&format!(
                                            "thinking: {} (clamped from {} for {})",
                                            clamped.as_str(),
                                            parsed.as_str(),
                                            env.model.id
                                        ));
                                    } else {
                                        app.push_notice(&format!("thinking: {}", clamped.as_str()));
                                    }
                                }
                                None => app.push_notice(&format!(
                                    "invalid thinking level '{level}' (off|minimal|low|medium|high|xhigh|max)"
                                )),
                            }
                            dirty = true;
                        }
                        TuiIntent::ResumeSession { id } => {
                            try_resume_session(&mut env, &mut app, &mut events_rx, &id).await;
                            dirty = true;
                        }
                        TuiIntent::Login { provider, method } => {
                            let home = env.cfg.home_dir.clone();
                            app.push_notice(&format!("logging in to {provider}..."));
                            tokio::spawn(run_login_task(
                                home,
                                provider.clone(),
                                method,
                                login_tx.clone(),
                            ));
                            dirty = true;
                        }
                        TuiIntent::Clear => {
                            env.runtime.clear_messages();
                            dirty = true;
                        }
                        TuiIntent::Interrupt => {
                            env.runtime.cancel();
                            dirty = true;
                        }
                        TuiIntent::AskQuestionAnswer { id, answer } => {
                            if pending_ask
                                .as_ref()
                                .map(|(pending_id, _)| pending_id == &id)
                                .unwrap_or(false)
                            {
                                if let Some((_, reply)) = pending_ask.take() {
                                    let _ = reply.send(answer);
                                }
                            }
                            dirty = true;
                        }
                        TuiIntent::UpdatePlan(plan) => {
                            env.runtime.set_plan(plan.clone());
                            app.set_plan(plan);
                            dirty = true;
                        }
                        TuiIntent::OpenExternalEditor => {
                            let editor = std::env::var("VISUAL")
                                .or_else(|_| std::env::var("EDITOR"))
                                .unwrap_or_else(|_| "vi".to_string());
                            let tmp_path = std::env::temp_dir()
                                .join(format!("porcupine-edit-{}.md", std::process::id()));
                            if let Err(e) = std::fs::write(&tmp_path, app.input()) {
                                app.push_notice(&format!("editor temp file failed: {e}"));
                            } else {
                                let _ = crossterm::terminal::disable_raw_mode();
                                let _ = crossterm::execute!(
                                    std::io::stdout(),
                                    crossterm::terminal::LeaveAlternateScreen
                                );
                                let status = std::process::Command::new(&editor)
                                    .arg(&tmp_path)
                                    .status();
                                let _ = crossterm::execute!(
                                    std::io::stdout(),
                                    crossterm::terminal::EnterAlternateScreen
                                );
                                let _ = crossterm::terminal::enable_raw_mode();
                                match status {
                                    Ok(s) if s.success() => {
                                        if let Ok(edited) = std::fs::read_to_string(&tmp_path) {
                                            app.set_input(edited.trim_end_matches('\n'));
                                        }
                                    }
                                    Ok(s) => {
                                        app.push_notice(&format!(
                                            "editor '{editor}' exited with status {s}"
                                        ));
                                    }
                                    Err(e) => {
                                        app.push_notice(&format!(
                                            "failed to launch editor '{editor}': {e}"
                                        ));
                                    }
                                }
                                let _ = std::fs::remove_file(&tmp_path);
                            }
                            dirty = true;
                        }
                        TuiIntent::SetScopedModels(refs) => {
                            env.cfg.scoped_models = refs.clone();
                            let _ = env.cfg.save();
                            refresh_choices(&env, &mut app).await;
                            let summary = if refs.is_empty() {
                                "all models".to_string()
                            } else {
                                format!("{} model(s)", refs.len())
                            };
                            app.push_notice(&format!("scoped models: {summary} (saved)"));
                            dirty = true;
                        }
                        TuiIntent::ForkSession { id, at_entry_id } => {
                            fork_and_switch(
                                &mut env,
                                &mut app,
                                &mut events_rx,
                                &id,
                                at_entry_id.as_deref(),
                            )
                            .await;
                            dirty = true;
                        }
                        TuiIntent::Quit => break 'main,
                    }
                }
            }
            LoopEvent::CatalogSynced(Some(new_catalog)) => {
                let prev_count = env.catalog.models().len();
                let new_count = new_catalog.models().len();
                let active_provider = env.model.provider.as_str().to_string();
                let active_id = env.model.id.clone();
                env.catalog = new_catalog;
                if let Some(updated_model) = env.catalog.find(Some(&active_provider), &active_id) {
                    env.model = updated_model;
                    let clamped = env.model.clamp_thinking_level(env.cfg.thinking_level);
                    env.cfg.thinking_level = clamped;
                    env.runtime.set_thinking_level(clamped);
                    app.set_model(&env.model.id, clamped);
                    app.set_thinking_levels(
                        env.model
                            .supported_thinking_levels()
                            .iter()
                            .map(|l| l.as_str().to_string())
                            .collect(),
                    );
                    app.set_thinking_level(clamped.as_str());
                }
                refresh_choices(&env, &mut app).await;
                if new_count > prev_count {
                    app.push_notice(&format!(
                        "models synced (+{} new)",
                        new_count - prev_count
                    ));
                }
                dirty = true;
            }
            LoopEvent::CatalogSynced(None) => {}
            LoopEvent::Tick => {
                app.tick();
                dirty = true;
            }
            LoopEvent::FrameFlush => {
                // Frame budget elapsed; the top of `'main` will draw immediately.
            }
        }
    }

    terminal.restore()?;
    // Auto-delete any empty (0-message) sessions — including this session if
    // the user exited without sending a single message.
    if let Some(store) = &env.store {
        let _ = store.prune_empty_sessions(None);
    }
    catalog_sync_handle.abort();
    for handle in bridge_handles {
        handle.abort();
    }
    env.proactivity.shutdown();
    env.bridges.shutdown().await;
    env.tasks.shutdown().await;
    env.lsp.shutdown().await;
    env.mcp.shutdown().await;
    println!("goodbye");
    Ok(())
}

struct ActiveBridgeProgress {
    step: std::sync::atomic::AtomicUsize,
    running_tool: std::sync::Mutex<Option<String>>,
}

fn active_bridge_progress() -> &'static ActiveBridgeProgress {
    static PROGRESS: std::sync::OnceLock<ActiveBridgeProgress> = std::sync::OnceLock::new();
    PROGRESS.get_or_init(|| ActiveBridgeProgress {
        step: std::sync::atomic::AtomicUsize::new(0),
        running_tool: std::sync::Mutex::new(None),
    })
}

fn format_active_bridge_status() -> String {
    let prog = active_bridge_progress();
    let step = prog.step.load(std::sync::atomic::Ordering::Relaxed).max(1);
    let tool = prog
        .running_tool
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    match tool {
        Some(t) => format!("step {step}, running: {t}"),
        None => format!("step {step}"),
    }
}

fn tool_emoji(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("mcp_") {
        "🔌"
    } else if matches!(lower.as_str(), "grep" | "find" | "web_search" | "session_search") {
        "🔍"
    } else if matches!(lower.as_str(), "read" | "notebook_read") {
        "📖"
    } else if matches!(lower.as_str(), "edit" | "write") {
        "✏️"
    } else if lower == "bash" || lower.starts_with("bg_") {
        "💻"
    } else if matches!(lower.as_str(), "capability_search" | "repo_map") {
        "📚"
    } else if lower == "subagent" || lower.ends_with("_subagent") || lower == "check_messages" {
        "🤖"
    } else if lower.starts_with("browser_") || lower == "web_extract" {
        "🌐"
    } else if matches!(lower.as_str(), "memory" | "plan" | "tasks" | "projects") {
        "🧠"
    } else {
        "⚙️"
    }
}

fn compact_tool_line(name: &str, args_preview: &str) -> String {
    let emoji = tool_emoji(name);
    let cleaned = args_preview
        .trim()
        .replace('\n', " ")
        .trim_matches(|c| c == '{' || c == '}')
        .trim()
        .to_string();
    if cleaned.is_empty() {
        format!("{emoji} `{name}`")
    } else {
        let mut short: String = cleaned.chars().take(48).collect();
        if cleaned.chars().count() > 48 {
            short.push('…');
        }
        format!("{emoji} `{name}`: \"{short}\"")
    }
}

#[derive(Clone)]
struct BridgeCmdContext {
    rt: Arc<AgentRuntime>,
    bridges: Arc<BridgeManager>,
    tasks: Arc<TaskScheduler>,
    proactivity: Arc<ProactivityEngine>,
    snapshots: Option<Arc<porcupine_storage::snapshot::SnapshotManager>>,
    catalog: ModelCatalog,
    home_dir: PathBuf,
    cwd: PathBuf,
    slot: Arc<tokio::sync::Mutex<()>>,
}

fn dispatch_bridge_inbound(
    msg: porcupine_server::bridges::BridgeInbound,
    bctx: BridgeCmdContext,
) {
    tokio::spawn(async move {
        let BridgeCmdContext {
            rt,
            bridges,
            tasks,
            proactivity,
            snapshots,
            catalog,
            home_dir,
            cwd,
            slot,
        } = bctx;
        let is_discord = msg.bridge == "discord";
        let trimmed = msg.text.trim();
        let mid = msg.message_id.as_deref();

        // Support `/skill:<name> <prompt>` expansion directly from Discord.
        let mut effective_text = msg.text.clone();
        if trimmed.starts_with("/skill:") {
            if let Some(expanded) = rt.expand_skill_prompt(trimmed) {
                effective_text = expanded;
            }
        }

        // Instant non-blocking remote `/commands` and `!commands` from Discord/bridges.
        if !trimmed.starts_with("/skill:") {
            if let Some(cmd_rest) = trimmed
                .strip_prefix('/')
                .or_else(|| trimmed.strip_prefix('!'))
            {
                let mut parts = cmd_rest.splitn(2, char::is_whitespace);
                let cmd = parts.next().unwrap_or("").trim().to_ascii_lowercase();
                let arg = parts.next().unwrap_or("").trim();
                let reply: Option<String> = match cmd.as_str() {
                    "help" | "commands" => Some(
                        "**Porcupine Discord Commands** (`/` or `!`)\n\
                         `/status` · `/tokens` · `/usage` · `/cost` — live status & cache/token breakdown\n\
                         `/model [query]` · `/thinking [level]` · `/adaptive [on|off]` · `/mode [auto|normal|ask]`\n\
                         `/compact` · `/new` · `/clear` — compact context or start a fresh chat\n\
                         `/steer <msg>` · `/cancel` · `/kill [@name|all]` — control turns & subagents\n\
                         `/subagents` · `/plan` · `/tasks` · `/remind <min>m <text>`\n\
                         `/memory [search <q>]` · `/learning [distill|search <q>]`\n\
                         `/proactive [on|off|now|status]` · `/triggers`\n\
                         `/undo` · `/redo` · `/diff` · `/skill:<name> <prompt>`"
                            .to_string(),
                    ),
                    "status" => {
                        let model = rt.model();
                        let cfg = rt.config_snapshot();
                        let ctx_tok = rt.last_prompt_tokens();
                        let pct = if model.context_window > 0 {
                            (ctx_tok as f64 / model.context_window as f64) * 100.0
                        } else {
                            0.0
                        };
                        let busy = if slot.try_lock().is_err() {
                            format!("working · {}", format_active_bridge_status())
                        } else {
                            "idle".to_string()
                        };
                        let pro_line = proactivity.status_line();
                        Some(format!(
                            "**Porcupine Status** ({busy})\n\
                             • Model: `{}` (`{}`)\n\
                             • Mode: `{}` · Context: `{:.1}%` ({}/{})\n\
                             • Subagents: {} · Tasks: {}\n\
                             • {pro_line}",
                            model.full_ref(),
                            cfg.thinking_level.as_str(),
                            cfg.mode.label(),
                            pct,
                            ctx_tok,
                            model.context_window,
                            rt.subagents().len(),
                            tasks.list().len(),
                        ))
                    }
                    "tokens" | "cache" | "usage" | "cost" => {
                        let d = rt.token_diagnostics();
                        let u = rt.usage();
                        let model = rt.model();
                        let ctx_tok = rt.last_prompt_tokens();
                        let pct = if model.context_window > 0 {
                            (ctx_tok as f64 / model.context_window as f64) * 100.0
                        } else {
                            0.0
                        };
                        let total_in = u.input_tokens + u.cache_read_tokens + u.cache_write_tokens;
                        let hit_pct = if total_in > 0 {
                            (u.cache_read_tokens as f64 / total_in as f64) * 100.0
                        } else {
                            0.0
                        };
                        Some(format!(
                            "**Token & Cache Diagnostics**\n\
                             • Context: `{ctx_tok}` / `{}` (`{pct:.1}%`) · Messages: `{}`\n\
                             • Input: `{}` · Output: `{}` · Cache read: `{}` (`{hit_pct:.1}%` hit) · Cache write: `{}`\n\
                             • Session cost: `${:.4}` · Est. cache savings: `${:.4}`",
                            model.context_window,
                            rt.message_count(),
                            u.input_tokens,
                            u.output_tokens,
                            u.cache_read_tokens,
                            u.cache_write_tokens,
                            rt.cost_usd(),
                            d.estimated_cache_savings_usd,
                        ))
                    }
                    "mode" => {
                        if arg.is_empty() {
                            Some(format!(
                                "Current mode: `{}` (use `/mode auto|normal|ask`).",
                                rt.config_snapshot().mode.label()
                            ))
                        } else {
                            match InteractionMode::parse(arg) {
                                Some(mode) => {
                                    rt.set_mode(mode);
                                    Some(format!("Mode switched to `{}`.", mode.label()))
                                }
                                None => Some("Usage: `/mode auto|normal|ask`".to_string()),
                            }
                        }
                    }
                    "thinking" | "reasoning" => {
                        let model = rt.model();
                        let supported: Vec<&str> = model
                            .supported_thinking_levels()
                            .iter()
                            .map(|l| l.as_str())
                            .collect();
                        if arg.is_empty() {
                            Some(format!(
                                "Thinking level: `{}` (supported: `{}`).",
                                rt.config_snapshot().thinking_level.as_str(),
                                supported.join(", ")
                            ))
                        } else {
                            match ThinkingLevel::parse(arg) {
                                Some(lvl) => {
                                    let clamped = model.clamp_thinking_level(lvl);
                                    rt.set_thinking_level(clamped);
                                    Some(format!(
                                        "Thinking level set to `{}`.",
                                        clamped.as_str()
                                    ))
                                }
                                None => Some(format!(
                                    "Unknown level `{arg}`. Supported: `{}`",
                                    supported.join(", ")
                                )),
                            }
                        }
                    }
                    "adaptive" => match arg.to_ascii_lowercase().as_str() {
                        "" | "status" => Some(format!(
                            "Adaptive thinking is `{}`.",
                            if rt.adaptive_thinking() { "on" } else { "off" }
                        )),
                        "on" | "true" | "1" => {
                            rt.set_adaptive_thinking(true);
                            Some("Adaptive thinking enabled.".to_string())
                        }
                        "off" | "false" | "0" => {
                            rt.set_adaptive_thinking(false);
                            Some("Adaptive thinking disabled.".to_string())
                        }
                        _ => Some("Usage: `/adaptive on|off`".to_string()),
                    },
                    "model" | "models" => {
                        if arg.is_empty() {
                            let m = rt.model();
                            Some(format!(
                                "Active model: `{}` (context: `{}`, reasoning: `{}`). Use `/model <query>` to search.",
                                m.full_ref(),
                                m.context_window,
                                m.reasoning
                            ))
                        } else {
                            let q = arg.to_ascii_lowercase();
                            let matches: Vec<String> = catalog
                                .models()
                                .into_iter()
                                .filter(|m| {
                                    m.full_ref().to_ascii_lowercase().contains(&q)
                                        || m.name.to_ascii_lowercase().contains(&q)
                                })
                                .take(12)
                                .map(|m| format!("• `{}` — {}", m.full_ref(), m.name))
                                .collect();
                            if matches.is_empty() {
                                Some(format!("No catalog models matching `{arg}`."))
                            } else {
                                Some(format!(
                                    "**Matching Models** (switch in TUI or `settings.json`):\n{}",
                                    matches.join("\n")
                                ))
                            }
                        }
                    }
                    "compact" => {
                        let out = rt.compact_now_with_summary().await;
                        Some(format!(
                            "🗜️ Compacted {} entries (~{} → ~{} tokens).",
                            out.pruned_entries, out.tokens_before, out.tokens_after
                        ))
                    }
                    "new" | "clear" => {
                        let rt_bg = rt.clone();
                        tokio::spawn(async move {
                            let _ = rt_bg.distill_learnings().await;
                        });
                        rt.clear_messages();
                        Some("✨ Started a fresh conversation (previous learnings queued for distillation).".to_string())
                    }
                    "cancel" => {
                        let status = format_active_bridge_status();
                        rt.cancel();
                        Some(format!("⏹ Cancelled active Main Agent turn ({status}). Running subagents stay alive — use `/kill @<name>` to stop one."))
                    }
                    "kill" => {
                        if arg.eq_ignore_ascii_case("all") {
                            rt.cancel();
                            rt.cancel_all_subagents();
                            Some("⏹ Cancelled Main Agent and all active subagents.".to_string())
                        } else if !arg.is_empty() {
                            if rt.kill_subagent(arg) {
                                Some(format!("⏹ Stopped subagent `{arg}`."))
                            } else {
                                Some(format!("No active subagent matching `{arg}`."))
                            }
                        } else {
                            rt.cancel();
                            Some("⏹ Cancelled Main Agent turn (use `/kill @<name>` or `/kill all` for subagents).".to_string())
                        }
                    }
                    "steer" => {
                        if arg.is_empty() {
                            Some("Usage: `/steer <instruction>`".to_string())
                        } else {
                            rt.steer(arg);
                            if is_discord {
                                if let Some(m) = mid {
                                    bridges.discord().add_reaction(&msg.target, m, "%E2%9A%A1").await;
                                }
                                let status = format_active_bridge_status();
                                Some(format!(
                                    "⚡ Steering current task ({status}). I'll incorporate your message on the next step."
                                ))
                            } else {
                                None
                            }
                        }
                    }
                    "subagents" => {
                        let runs = rt.subagents();
                        if runs.is_empty() {
                            Some("No subagents in this session.".to_string())
                        } else {
                            let lines: Vec<String> = runs
                                .iter()
                                .take(12)
                                .map(|r| {
                                    format!(
                                        "• **@{}** (`{}`) — {} · {} steps",
                                        r.name,
                                        r.status.label(),
                                        r.phase,
                                        r.steps
                                    )
                                })
                                .collect();
                            Some(format!("**Subagents**\n{}", lines.join("\n")))
                        }
                    }
                    "plan" => match rt.plan() {
                        Some(plan) if !plan.steps.is_empty() => {
                            let lines: Vec<String> = plan
                                .steps
                                .iter()
                                .enumerate()
                                .map(|(i, s)| {
                                    let icon = match s.status {
                                        porcupine_core::PlanStepStatus::Done => "✅",
                                        porcupine_core::PlanStepStatus::Active => "🔄",
                                        porcupine_core::PlanStepStatus::Blocked => "⛔",
                                        porcupine_core::PlanStepStatus::Pending => "⬜",
                                        _ => "•",
                                    };
                                    format!("{icon} {}. {}", i + 1, s.text)
                                })
                                .collect();
                            Some(format!("**Plan: {}**\n{}", plan.goal, lines.join("\n")))
                        }
                        _ => Some("No active plan yet.".to_string()),
                    },
                    "tasks" | "cron" => {
                        let list = tasks.list();
                        if list.is_empty() {
                            Some("No scheduled tasks yet.".to_string())
                        } else {
                            let lines: Vec<String> = list
                                .iter()
                                .take(15)
                                .map(|t| {
                                    let next = t
                                        .next_run_at
                                        .map(|dt| {
                                            dt.with_timezone(&chrono::Local)
                                                .format("%Y-%m-%d %H:%M")
                                                .to_string()
                                        })
                                        .unwrap_or_else(|| "—".to_string());
                                    format!(
                                        "• **{}** (`{}`) — next `{next}`",
                                        t.title,
                                        t.schedule.describe()
                                    )
                                })
                                .collect();
                            Some(format!("**Scheduled Tasks**\n{}", lines.join("\n")))
                        }
                    }
                    "remind" => {
                        let mut parts = arg.splitn(2, char::is_whitespace);
                        let when = parts.next().unwrap_or("").trim();
                        let text = parts.next().unwrap_or("").trim();
                        if when.is_empty() || text.is_empty() {
                            Some("Usage: `/remind <10m|2h> <reminder text>`".to_string())
                        } else {
                            let secs = if let Some(m) = when.strip_suffix('m') {
                                m.parse::<u64>().ok().map(|v| v * 60)
                            } else if let Some(h) = when.strip_suffix('h') {
                                h.parse::<u64>().ok().map(|v| v * 3600)
                            } else if let Some(s) = when.strip_suffix('s') {
                                s.parse::<u64>().ok()
                            } else {
                                when.parse::<u64>().ok().map(|v| v * 60)
                            };
                            match secs {
                                Some(s) if s > 0 => {
                                    let fire_at =
                                        chrono::Utc::now() + chrono::Duration::seconds(s as i64);
                                    match tasks.create(NewTask::new(
                                        text,
                                        text,
                                        TaskSchedule::Once { at: fire_at },
                                    )) {
                                        Ok(rec) => Some(format!(
                                            "⏰ Reminder set for `{}`: **{}**",
                                            fire_at
                                                .with_timezone(&chrono::Local)
                                                .format("%H:%M:%S"),
                                            rec.title
                                        )),
                                        Err(e) => Some(format!("Failed to set reminder: {e}")),
                                    }
                                }
                                _ => Some("Invalid duration. Example: `/remind 15m check build`".to_string()),
                            }
                        }
                    }
                    "memory" => {
                        let store = MemoryStore::new(home_dir.clone());
                        if let Some(q) = arg.strip_prefix("search ") {
                            let hits = store.search(q.trim()).unwrap_or_default();
                            if hits.is_empty() {
                                Some(format!("No memory entries matching `{}`.", q.trim()))
                            } else {
                                let lines: Vec<String> = hits
                                    .into_iter()
                                    .take(12)
                                    .map(|(t, e)| format!("• `[{}]` {}", t.file_name(), e.text))
                                    .collect();
                                Some(format!("**Memory Search**\n{}", lines.join("\n")))
                            }
                        } else {
                            let entries = store.entries(MemoryTarget::Memory).unwrap_or_default();
                            if entries.is_empty() {
                                Some("Memory is empty.".to_string())
                            } else {
                                let lines: Vec<String> = entries
                                    .iter()
                                    .take(15)
                                    .map(|e| format!("• {}", e.text))
                                    .collect();
                                Some(format!("**MEMORY.md**\n{}", lines.join("\n")))
                            }
                        }
                    }
                    "learning" => {
                        if arg.eq_ignore_ascii_case("distill") {
                            let report = rt.distill_learnings().await;
                            Some(format!(
                                "🧠 Distilled session: {} new learning(s) saved.",
                                report.added
                            ))
                        } else {
                            let ls = porcupine_agent::learning::LearningStore::new(&home_dir);
                            let entries = ls.entries().unwrap_or_default();
                            if entries.is_empty() {
                                Some("No learnings recorded yet.".to_string())
                            } else {
                                let lines: Vec<String> = entries
                                    .iter()
                                    .take(15)
                                    .map(|e| format!("• `[{}]` {}", e.category, e.text))
                                    .collect();
                                Some(format!("**LEARNING.md**\n{}", lines.join("\n")))
                            }
                        }
                    }
                    "proactive" => match arg.to_ascii_lowercase().as_str() {
                        "" | "status" => Some(proactivity.status_line()),
                        "on" => {
                            let mut cfg = Config::load_default().unwrap_or_default();
                            cfg.proactivity.enabled = true;
                            let _ = cfg.save();
                            proactivity.update_config(cfg);
                            Some("Proactivity enabled.".to_string())
                        }
                        "off" => {
                            let mut cfg = Config::load_default().unwrap_or_default();
                            cfg.proactivity.enabled = false;
                            let _ = cfg.save();
                            proactivity.update_config(cfg);
                            Some("Proactivity disabled.".to_string())
                        }
                        "now" => match proactivity.trigger_now().await {
                            Ok(msg) => Some(format!("⚡ Proactive check-in: {msg:?}")),
                            Err(e) => Some(format!("Proactive check-in failed: {e}")),
                        },
                        _ => Some("Usage: `/proactive [on|off|now|status]`".to_string()),
                    },
                    "trigger" | "triggers" => {
                        let store = porcupine_server::TriggerStore::new(&home_dir);
                        let list = store.load();
                        if list.is_empty() {
                            Some("No event triggers configured.".to_string())
                        } else {
                            let lines: Vec<String> = list
                                .iter()
                                .take(12)
                                .map(|t| {
                                        format!(
                                            "• **{}** (`{}`) — `{:?}` · every {}s",
                                            t.name,
                                            if t.enabled { "on" } else { "off" },
                                            t.kind,
                                            t.interval_secs
                                        )
                                })
                                .collect();
                            Some(format!("**Event Triggers**\n{}", lines.join("\n")))
                        }
                    }
                    "undo" => match &snapshots {
                        Some(sm) => match sm.undo() {
                            Ok(res) => Some(format!(
                                "↩️ Undo: {} ({} file(s) changed).",
                                res.label, res.files_changed
                            )),
                            Err(e) => Some(format!("Undo failed: {e}")),
                        },
                        None => Some("Snapshots are not available in this workspace.".to_string()),
                    },
                    "redo" => match &snapshots {
                        Some(sm) => match sm.redo() {
                            Ok(res) => Some(format!(
                                "↪️ Redo: {} ({} file(s) changed).",
                                res.label, res.files_changed
                            )),
                            Err(e) => Some(format!("Redo failed: {e}")),
                        },
                        None => Some("Snapshots are not available in this workspace.".to_string()),
                    },
                    "diff" => match &snapshots {
                        Some(sm) => match sm.session_diff() {
                            Ok(d) if d.files_changed == 0 => {
                                Some("No uncommitted workspace changes since baseline.".to_string())
                            }
                            Ok(d) => {
                                let preview: String = d.unified_diff.chars().take(1_400).collect();
                                Some(format!(
                                    "**Diff** ({} files, +{} -{}):\n```diff\n{preview}\n```",
                                    d.files_changed, d.insertions, d.deletions
                                ))
                            }
                            Err(e) => Some(format!("Diff failed: {e}")),
                        },
                        None => Some("Snapshots are not available in this workspace.".to_string()),
                    },
                    "cwd" => Some(format!("Workspace: `{}`", cwd.display())),
                    other => Some(format!(
                        "Unknown command `/{other}`. Send `/help` to see all available Discord commands."
                    )),
                };
                if let Some(text) = reply {
                    if is_discord {
                        let _ = bridges.discord().send_reply(&msg.target, mid, &text).await;
                    } else {
                        let _ = bridges.send(&msg.bridge, &msg.target, &text).await;
                    }
                    return;
                }
                if cmd == "steer" {
                    return;
                }
            }
        }

        // If a turn is already active, queue this message as a follow-up instead
        // of stalling behind the lock, and send a crisp live status ack.
        if slot.try_lock().is_err() {
            rt.follow_up(&effective_text);
            if is_discord {
                if let Some(m) = mid {
                    bridges.discord().add_reaction(&msg.target, m, "%F0%9F%93%A5").await;
                }
                let status = format_active_bridge_status();
                let _ = bridges
                    .discord()
                    .send_reply(
                        &msg.target,
                        mid,
                        &format!(
                            "📥 Queued follow-up ({status}). I'll respond right after — or send `/steer` / `/cancel`."
                        ),
                    )
                    .await;
            }
            return;
        }

        let _guard = slot.lock().await;
        let prog = active_bridge_progress();
        prog.step.store(1, std::sync::atomic::Ordering::Relaxed);
        *prog.running_tool.lock().unwrap_or_else(|e| e.into_inner()) = None;

        if is_discord {
            if let Some(m) = mid {
                bridges.discord().add_reaction(&msg.target, m, "%F0%9F%91%80").await;
            }
        }

        // Keep Discord's typing indicator alive every 8 seconds for the whole turn.
        let typing_handle = if is_discord {
            let d = bridges.discord().clone();
            let target = msg.target.clone();
            Some(tokio::spawn(async move {
                let mut ticker = tokio::time::interval(std::time::Duration::from_secs(8));
                loop {
                    ticker.tick().await;
                    d.send_typing(&target).await;
                }
            }))
        } else {
            None
        };

        // Live editable Discord progress feed: tool activity with (×N) dedup,
        // compaction notices, and 60s "Still working..." heartbeat.
        let progress_handle = if is_discord {
            let d = bridges.discord().clone();
            let target = msg.target.clone();
            let reply_mid = msg.message_id.clone();
            let mut ev_rx = rt.subscribe();
            Some(tokio::spawn(async move {
                let started = tokio::time::Instant::now();
                let mut lines: Vec<(String, usize)> = Vec::new();
                let mut status_msg_id: Option<String> = None;
                let mut last_edit = tokio::time::Instant::now()
                    .checked_sub(std::time::Duration::from_secs(5))
                    .unwrap_or_else(tokio::time::Instant::now);
                let mut heartbeat = tokio::time::interval(std::time::Duration::from_secs(60));
                heartbeat.tick().await; // skip immediate t=0 tick
                let mut heartbeat_line: Option<String> = None;

                let render_feed = |lines: &[(String, usize)], hb: &Option<String>| -> String {
                    let start = lines.len().saturating_sub(14);
                    let mut out: Vec<String> = lines[start..]
                        .iter()
                        .map(|(line, count)| {
                            if *count > 1 {
                                format!("{line} (×{count})")
                            } else {
                                line.clone()
                            }
                        })
                        .collect();
                    if let Some(h) = hb {
                        out.push(h.clone());
                    }
                    out.join("\n")
                };

                loop {
                    let mut should_flush = false;
                    tokio::select! {
                        ev = ev_rx.recv() => match ev {
                            Ok(porcupine_core::AgentEvent::ToolStarted { name, arguments_preview, .. }) => {
                                let p = active_bridge_progress();
                                p.step.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                *p.running_tool.lock().unwrap_or_else(|e| e.into_inner()) =
                                    Some(name.clone());
                                let entry = compact_tool_line(&name, &arguments_preview);
                                if let Some(last) = lines.last_mut() {
                                    if last.0 == entry {
                                        last.1 += 1;
                                    } else {
                                        lines.push((entry, 1));
                                    }
                                } else {
                                    lines.push((entry, 1));
                                }
                                should_flush = true;
                            }
                            Ok(porcupine_core::AgentEvent::ToolFinished { .. }) => {
                                *active_bridge_progress()
                                    .running_tool
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = None;
                            }
                            Ok(porcupine_core::AgentEvent::Compaction { pruned_entries, tokens_before, tokens_after, .. }) => {
                                lines.push((
                                    format!(
                                        "🗜️ Compressed {pruned_entries} entries (~{tokens_before} → ~{tokens_after} tokens), continuing…"
                                    ),
                                    1,
                                ));
                                should_flush = true;
                            }
                            Ok(porcupine_core::AgentEvent::TurnFinished { .. })
                            | Ok(porcupine_core::AgentEvent::Cancelled { .. })
                            | Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            _ => {}
                        },
                        _ = heartbeat.tick() => {
                            let mins = (started.elapsed().as_secs() / 60).max(1);
                            let status = format_active_bridge_status();
                            heartbeat_line = Some(format!(
                                "⏳ Still working… ({mins} min elapsed — {status})"
                            ));
                            should_flush = true;
                        }
                    }

                    if should_flush
                        && last_edit.elapsed() >= std::time::Duration::from_millis(1500)
                    {
                        let body = render_feed(&lines, &heartbeat_line);
                        if !body.is_empty() {
                            match &status_msg_id {
                                None => {
                                    if let Ok(id) =
                                        d.send_reply(&target, reply_mid.as_deref(), &body).await
                                    {
                                        status_msg_id = Some(id);
                                    }
                                }
                                Some(id) => {
                                    let _ = d.edit_message(&target, id, &body).await;
                                }
                            }
                            last_edit = tokio::time::Instant::now();
                        }
                    }
                }
            }))
        } else {
            None
        };

        let result = rt.run_turn(&effective_text).await;
        if let Some(h) = typing_handle {
            h.abort();
        }
        if let Some(h) = progress_handle {
            h.abort();
        }
        *active_bridge_progress()
                                    .running_tool
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner()) = None;

        match result {
            Ok(outcome) => {
                if is_discord {
                    if let Some(m) = mid {
                        bridges.discord().remove_reaction(&msg.target, m, "%F0%9F%91%80").await;
                        bridges.discord().add_reaction(&msg.target, m, "%E2%9C%85").await;
                    }
                }
                if !outcome.text.trim().is_empty() {
                    let send_res = if is_discord {
                        bridges
                            .discord()
                            .send_reply(&msg.target, mid, &outcome.text)
                            .await
                    } else {
                        bridges.send(&msg.bridge, &msg.target, &outcome.text).await
                    };
                    if let Err(e) = send_res {
                        tracing::warn!("bridge reply failed: {e}");
                    }
                }
            }
            Err(e) => {
                if is_discord {
                    if let Some(m) = mid {
                        bridges.discord().remove_reaction(&msg.target, m, "%F0%9F%91%80").await;
                        bridges.discord().add_reaction(&msg.target, m, "%E2%9D%8C").await;
                    }
                    let _ = bridges
                        .discord()
                        .send_reply(&msg.target, mid, &format!("Error: {e}"))
                        .await;
                } else {
                    tracing::warn!("bridge turn failed: {e}");
                }
            }
        }
    });
}

fn run_daemon(cli: &Cli, action: &str) -> Result<()> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (cli, action);
        Err(PorcupineError::Config(
            "`porcupine-rs daemon` LaunchAgent management is only supported on macOS; run `porcupine-rs serve` under systemd or tmux.".to_string(),
        ))
    }
    #[cfg(target_os = "macos")]
    {
        let io_err = |e: std::io::Error| PorcupineError::Io(e.to_string());
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| PorcupineError::Config("HOME is not set".to_string()))?;
        let porcupine_home = cli.home.clone().unwrap_or_else(Config::resolve_home_dir);
        let label = "com.porcupine.daemon";
        let agents_dir = home.join("Library/LaunchAgents");
        let plist = agents_dir.join(format!("{label}.plist"));
        let log_dir = porcupine_home.join("logs");
        let out_log = log_dir.join("daemon.log");
        let err_log = log_dir.join("daemon-error.log");
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_default();
        let target = format!("gui/{uid}/{label}");
        match action.trim().to_ascii_lowercase().as_str() {
            "install" => {
                std::fs::create_dir_all(&agents_dir).map_err(io_err)?;
                std::fs::create_dir_all(&log_dir).map_err(io_err)?;
                let exe = std::env::current_exe().map_err(io_err)?;
                let path_env = std::env::var("PATH").unwrap_or_else(|_| {
                    "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin".to_string()
                });
                let mut env_xml = format!(
                    "    <key>HOME</key>\n    <string>{}</string>\n    <key>PATH</key>\n    <string>{}</string>\n    <key>PORCUPINE_RS_HOME</key>\n    <string>{}</string>\n",
                    home.display(),
                    path_env,
                    porcupine_home.display()
                );
                if let Ok(tok) = std::env::var("DISCORD_BOT_TOKEN") {
                    if !tok.trim().is_empty() {
                        env_xml.push_str(&format!(
                            "    <key>DISCORD_BOT_TOKEN</key>\n    <string>{}</string>\n",
                            tok.trim()
                        ));
                    }
                }
                let xml = format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
                     <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
                     <plist version=\"1.0\">\n\
                     <dict>\n\
                     \x20 <key>Label</key>\n\
                     \x20 <string>{label}</string>\n\
                     \x20 <key>ProgramArguments</key>\n\
                     \x20 <array>\n\
                     \x20   <string>{}</string>\n\
                     \x20   <string>serve</string>\n\
                     \x20 </array>\n\
                     \x20 <key>EnvironmentVariables</key>\n\
                     \x20 <dict>\n\
                     {env_xml}\
                     \x20 </dict>\n\
                     \x20 <key>RunAtLoad</key>\n\
                     \x20 <true/>\n\
                     \x20 <key>KeepAlive</key>\n\
                     \x20 <true/>\n\
                     \x20 <key>StandardOutPath</key>\n\
                     \x20 <string>{}</string>\n\
                     \x20 <key>StandardErrorPath</key>\n\
                     \x20 <string>{}</string>\n\
                     \x20 <key>ThrottleInterval</key>\n\
                     \x20 <integer>10</integer>\n\
                     </dict>\n\
                     </plist>\n",
                    exe.display(),
                    out_log.display(),
                    err_log.display()
                );
                std::fs::write(&plist, xml).map_err(io_err)?;
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &target])
                    .status();
                let st = std::process::Command::new("launchctl")
                    .args(["bootstrap", &format!("gui/{uid}")])
                    .arg(&plist)
                    .status()
                    .map_err(io_err)?;
                println!("installed LaunchAgent: {}", plist.display());
                println!("logs: {}", out_log.display());
                if !st.success() {
                    println!(
                        "note: launchctl bootstrap exited with {st}; run `porcupine-rs daemon start` if needed."
                    );
                }
                Ok(())
            }
            "start" => {
                let st = std::process::Command::new("launchctl")
                    .args(["kickstart", "-k", &target])
                    .status()
                    .map_err(io_err)?;
                if st.success() {
                    println!("started {label}");
                    Ok(())
                } else {
                    Err(PorcupineError::Other(format!(
                        "failed to start {label} (run `porcupine-rs daemon install` first)"
                    )))
                }
            }
            "stop" => {
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &target])
                    .status();
                println!("stopped {label}");
                Ok(())
            }
            "uninstall" => {
                let _ = std::process::Command::new("launchctl")
                    .args(["bootout", &target])
                    .status();
                if plist.exists() {
                    let _ = std::fs::remove_file(&plist);
                }
                println!("uninstalled {label}");
                Ok(())
            }
            "status" => {
                let installed = plist.is_file();
                let out = std::process::Command::new("launchctl")
                    .args(["print", &target])
                    .output();
                let running = out.as_ref().map(|o| o.status.success()).unwrap_or(false);
                println!("daemon={label} installed={installed} running={running}");
                println!("plist={}", plist.display());
                println!("logs={}", out_log.display());
                Ok(())
            }
            "logs" => {
                for p in [&out_log, &err_log] {
                    println!("==> {} <==", p.display());
                    if let Ok(content) = std::fs::read_to_string(p) {
                        let lines: Vec<&str> = content.lines().collect();
                        let start = lines.len().saturating_sub(40);
                        for line in &lines[start..] {
                            println!("{line}");
                        }
                    } else {
                        println!("(no log yet)");
                    }
                }
                Ok(())
            }
            other => Err(PorcupineError::Config(format!(
                "unknown daemon action `{other}` (expected: install | uninstall | start | stop | status | logs)"
            ))),
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    match &cli.command {
        Some(Command::Serve) => run_serve(&cli).await,
        Some(Command::Login { provider }) => run_login(&cli, provider).await,
        Some(Command::Models { query }) => run_models(&cli, query.as_deref()),
        Some(Command::Attach { url }) => attach::run_attach(url).await,
        Some(Command::Daemon { action }) => run_daemon(&cli, action),
        None => {
            use std::io::{IsTerminal, Read};
            let piped = if !std::io::stdin().is_terminal() {
                let mut buf = String::new();
                let _ = std::io::stdin().read_to_string(&mut buf);
                let trimmed = buf.trim().to_string();
                (!trimmed.is_empty()).then_some(trimmed)
            } else {
                None
            };
            match (&cli.prompt, piped) {
                (Some(prompt), Some(stdin_text)) => {
                    let combined = format!("{prompt}\n\n{stdin_text}");
                    run_headless(&cli, &combined).await
                }
                (Some(prompt), None) => run_headless(&cli, prompt).await,
                (None, Some(stdin_text)) => run_headless(&cli, &stdin_text).await,
                (None, None) => run_tui(&cli).await,
            }
        }
    }
}

#[tokio::main]
async fn main() {
    init_tracing();
    let cli = Cli::parse();
    if let Some(home) = &cli.home {
        std::env::set_var("PORCUPINE_RS_HOME", home);
    }
    if let Err(e) = run(cli).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headless_prompt() {
        let cli = Cli::try_parse_from(["porcupine-rs", "-p", "hello world"]).unwrap();
        assert_eq!(cli.prompt.as_deref(), Some("hello world"));
        assert!(cli.command.is_none());
        assert!(!cli.no_session);
    }

    #[test]
    fn parses_global_flags_and_serve_subcommand() {
        let cli = Cli::try_parse_from([
            "porcupine-rs",
            "--model",
            "claude-x",
            "--provider",
            "anthropic",
            "--cwd",
            "/tmp",
            "--no-session",
            "--hud",
            "compact",
            "--mode",
            "auto",
            "--thinking",
            "high",
            "--sandbox",
            "serve",
            "--port",
            "9001",
            "--bind",
            "127.0.0.1",
            "--web-dir",
            "/tmp/web",
        ])
        .unwrap();
        assert_eq!(cli.model.as_deref(), Some("claude-x"));
        assert_eq!(cli.provider.as_deref(), Some("anthropic"));
        assert!(cli.no_session);
        assert!(cli.sandbox);
        assert_eq!(cli.hud.as_deref(), Some("compact"));
        assert_eq!(cli.mode.as_deref(), Some("auto"));
        assert_eq!(cli.thinking.as_deref(), Some("high"));
        assert!(matches!(cli.command, Some(Command::Serve)));
        assert_eq!(cli.port, Some(9001));
        assert_eq!(
            cli.web_dir.as_deref(),
            Some(std::path::Path::new("/tmp/web"))
        );
    }

    #[test]
    fn parses_login_and_models() {
        let cli = Cli::try_parse_from(["porcupine-rs", "login", "openai"]).unwrap();
        match cli.command {
            Some(Command::Login { provider }) => assert_eq!(provider, "openai"),
            other => panic!("unexpected command: {other:?}"),
        }
        let cli = Cli::try_parse_from(["porcupine-rs", "models", "claude"]).unwrap();
        match cli.command {
            Some(Command::Models { query }) => assert_eq!(query.as_deref(), Some("claude")),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn rejects_unknown_flag() {
        assert!(Cli::try_parse_from(["porcupine-rs", "--definitely-not-a-flag"]).is_err());
    }

    #[test]
    fn config_overrides_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "porcupine-rs",
            "--home",
            tmp.path().to_str().unwrap(),
            "--cwd",
            tmp.path().to_str().unwrap(),
            "--model",
            "m1",
            "--provider",
            "p1",
            "--mode",
            "auto",
            "--hud",
            "minimal",
            "--thinking",
            "low",
            "--no-session",
            "-p",
            "hi",
        ])
        .unwrap();
        let cfg = prepare_config(&cli).unwrap();
        assert_eq!(cfg.default_model.as_deref(), Some("m1"));
        assert_eq!(cfg.default_provider.as_deref(), Some("p1"));
        assert_eq!(cfg.mode, InteractionMode::Auto);
        assert_eq!(cfg.hud_mode, HudMode::Minimal);
        assert_eq!(cfg.thinking_level, ThinkingLevel::Low);
        assert!(cfg.no_session);
        assert_eq!(cfg.home_dir, tmp.path());
        assert_eq!(cfg.cwd, std::fs::canonicalize(tmp.path()).unwrap());
    }

    #[test]
    fn preview_of_picks_first_user_text() {
        let messages = vec![
            Message::assistant_text("hello"),
            Message::user("  fix the\n tests  "),
        ];
        assert_eq!(preview_of(&messages), "fix the tests");
        assert_eq!(preview_of(&[]), "");
    }

    #[test]
    fn login_prompt_text_formats_browser_and_device() {
        let browser = LoginPrompt::Browser {
            url: "https://example.test/auth".to_string(),
            instructions: "paste the code back".to_string(),
        };
        let text = login_prompt_text(&browser);
        assert!(text.contains("https://example.test/auth"));
        assert!(text.contains("paste the code back"));

        let device = LoginPrompt::DeviceCode {
            user_code: "ABCD-1234".to_string(),
            verification_uri: "https://example.test/device".to_string(),
            verification_uri_complete: None,
            interval_seconds: 5,
            expires_in_seconds: 600,
        };
        let text = login_prompt_text(&device);
        assert!(text.contains("ABCD-1234"));
        assert!(text.contains("https://example.test/device"));
    }

    #[test]
    fn parse_remind_at_handles_delays_and_rfc3339() {
        let now = Utc::now();
        let later = parse_remind_at("+10m").expect("+10m parses");
        assert!(later > now + chrono::Duration::seconds(9 * 60));
        assert!(later < now + chrono::Duration::seconds(11 * 60));
        let bare = parse_remind_at("2h").expect("2h parses");
        assert!(bare > now + chrono::Duration::seconds(119 * 60));
        assert!(parse_remind_at("2030-01-02T03:04:05Z").is_some());
        assert!(parse_remind_at("tomorrow").is_none());
        assert!(parse_remind_at("+0m").is_none());
    }

    #[test]
    fn parse_schedule_spec_reads_all_three_kinds() {
        assert!(matches!(
            parse_schedule_spec("cron:*/5 * * * *"),
            Some(TaskSchedule::Cron { ref expr }) if expr == "*/5 * * * *"
        ));
        assert!(matches!(
            parse_schedule_spec("interval:90"),
            Some(TaskSchedule::Interval { seconds: 90 })
        ));
        assert!(matches!(
            parse_schedule_spec("once:2030-01-02T03:04:05Z"),
            Some(TaskSchedule::Once { .. })
        ));
        assert!(parse_schedule_spec("interval:0").is_none());
        assert!(parse_schedule_spec("hourly").is_none());
    }

    #[test]
    fn resolve_task_id_matches_id_prefix_and_unique_title() {
        let tasks = vec![
            porcupine_tools::tasks::TaskRecord {
                id: "task-aaaa1111".into(),
                title: "Nightly report".into(),
                prompt: "p".into(),
                schedule: TaskSchedule::Interval { seconds: 60 },
                enabled: true,
                created_at: Utc::now(),
                next_run_at: None,
                last_run_at: None,
                runs: Vec::new(),
            },
            porcupine_tools::tasks::TaskRecord {
                id: "task-bbbb2222".into(),
                title: "Backup".into(),
                prompt: "p".into(),
                schedule: TaskSchedule::Interval { seconds: 60 },
                enabled: true,
                created_at: Utc::now(),
                next_run_at: None,
                last_run_at: None,
                runs: Vec::new(),
            },
        ];
        assert_eq!(
            resolve_task_id(&tasks, "task-aaaa1111").as_deref(),
            Some("task-aaaa1111")
        );
        assert_eq!(
            resolve_task_id(&tasks, "task-b").as_deref(),
            Some("task-bbbb2222")
        );
        assert_eq!(
            resolve_task_id(&tasks, "nightly report").as_deref(),
            Some("task-aaaa1111")
        );
        assert_eq!(resolve_task_id(&tasks, "missing"), None);
    }

    #[tokio::test]
    async fn extra_tools_register_expected_names() {
        let dir = std::env::temp_dir().join(format!(
            "porcupine-cli-extra-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let tasks = TaskScheduler::start(dir.clone());
        let cfg = Config::default();
        let bridges = BridgeManager::from_config(&cfg.bridges);
        let extensions = ExtensionManager::disabled();
        let lsp = LspManager::new(porcupine_core::LspConfig::default());
        let extra = build_extra_tools(Vec::new(), &tasks, None, &bridges, &extensions, &lsp);
        let registry = build_registry(&extra, false);
        for expected in [
            "memory",
            "projects",
            "tasks",
            "session_search",
            "ask_question",
            "notebook_read",
            "visualize",
            "computer_use",
            "browser_navigate",
            "browser_extract",
            "browser_screenshot",
        ] {
            assert!(registry.contains(expected), "missing tool {expected}");
        }
        tasks.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn tui_ask_callback_forwards_and_maps_empty_answer_to_none() {
        let (tx, mut rx) = mpsc::unbounded_channel::<AskUiEvent>();
        let cb: Arc<dyn AskQuestionCallback> = Arc::new(TuiAskCallback { tx });
        let request = AskQuestionRequest {
            question: "Proceed?".into(),
            options: vec!["yes".into(), "no".into()],
            allow_free_text: false,
        };
        let asked = {
            let cb = cb.clone();
            let req = request.clone();
            tokio::spawn(async move { cb.ask(req).await })
        };
        let ev = rx.recv().await.expect("question event");
        assert_eq!(ev.request.question, "Proceed?");
        assert_eq!(
            ev.request.options,
            vec!["yes".to_string(), "no".to_string()]
        );
        let _ = ev.reply.send("yes".to_string());
        assert_eq!(asked.await.unwrap().unwrap().as_deref(), Some("yes"));

        // Empty answer (Esc in the modal) resolves as cancelled (None).
        let asked = {
            let cb = cb.clone();
            tokio::spawn(async move { cb.ask(request).await })
        };
        let ev = rx.recv().await.expect("second question event");
        let _ = ev.reply.send(String::new());
        assert_eq!(asked.await.unwrap().unwrap(), None);
    }
}
