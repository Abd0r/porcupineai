//! `porcupine-server`: axum HTTP + WebSocket RPC server and MCP client.

pub mod bridges;
pub mod http;
pub mod mcp;
pub mod mcp_catalog;
pub mod mcp_oauth;
pub mod mcp_skills;
pub mod proactivity;
pub mod routes;
pub mod triggers;
pub mod ws;

pub use http::{build_router, serve_http, serve_http_with, AppState, ServerConfig, ServerHandle};
pub use mcp::{
    extract_prompt_text, extract_resource_text, extract_text, parse_sse_response, McpClient,
    McpClientHandle, McpManager, McpPromptArgument, McpPromptInfo, McpResourceInfo,
    McpServerStatus, McpToolInfo, McpTransportConfig,
};
pub use mcp_catalog::{
    auto_discover_connected_presets, auto_discover_connected_presets_with_auth, find_preset,
    missing_env_vars, preset_to_config, preset_to_config_with_oauth, McpPreset, PresetTransport,
    MCP_CATALOG,
};
pub use mcp_oauth::{
    ensure_fresh_mcp_token, google_scopes_for, has_mcp_oauth_token, import_google_client_file,
    is_google_mcp, load_mcp_oauth_token, remove_mcp_oauth_token, resolve_google_client,
    run_google_oauth_flow, run_mcp_oauth_flow, McpOAuthRecord, GOOGLE_CLIENT_FILE,
    GOOGLE_TOKENS_FILE,
};
pub use mcp_skills::{official_skill_url, sync_mcp_skills};
pub use proactivity::{ProactivityEngine, TickOutcome, HEARTBEAT_OK};
pub use triggers::{TriggerKind, TriggerRecord, TriggerStore, TriggeredEvent};
pub use ws::{ws_api_handler, QuestionBroker, WsQuestion};
