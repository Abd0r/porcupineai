//! Minimal, real MCP (Model Context Protocol) client supporting stdio and
//! HTTP/SSE (Streamable HTTP) transports for tool discovery and invocation.
//!
//! On top of the raw client this module provides [`McpManager`], which
//! connects every server listed in [`porcupine_core::Config::mcp_servers`],
//! wraps the discovered tools as `ToolTrait` implementations (via
//! `porcupine_tools::mcp_bridge`) named `mcp_<server>_<tool>`, enforces the
//! fail-closed allowlist and reports per-server status.

use porcupine_core::{Config, McpServerConfig, McpServerTransport, PorcupineError, Result};
use porcupine_tools::mcp_bridge::{
    annotations_read_only, tool_allowed, McpInvoker, McpItemArgument, McpItemDescriptor,
    McpResourceInvoker, McpResourceTools, McpServerResources, McpTool,
};
use porcupine_tools::ToolRegistry;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone)]
pub enum McpTransportConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
    Http {
        url: String,
        headers: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, rename = "inputSchema", alias = "input_schema")]
    pub input_schema: Value,
    /// Optional MCP tool annotations (`readOnlyHint`, ...).
    #[serde(default)]
    pub annotations: Value,
}

impl McpToolInfo {
    /// True when the server explicitly marked this tool read-only.
    pub fn read_only(&self) -> bool {
        annotations_read_only(&self.annotations)
    }
}

/// One MCP resource descriptor, as returned by `resources/list`.
///
/// Mirrors the MCP schema (`uri`, `name`, `description`, `mimeType`) so the
/// struct round-trips through `serde_json`. A resource is a piece of
/// server-owned content addressable by URI (a file, a database row, a doc).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpResourceInfo {
    /// Resource URI (`file:///…`, `postgres://…`, a custom scheme).
    pub uri: String,
    /// Human-readable name.
    #[serde(default)]
    pub name: String,
    /// What the resource contains.
    #[serde(default)]
    pub description: String,
    /// MIME type of the content, when the server reported one.
    #[serde(
        default,
        rename = "mimeType",
        alias = "mime_type",
        skip_serializing_if = "Option::is_none"
    )]
    pub mime_type: Option<String>,
}

/// One MCP prompt argument, as returned by `prompts/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

/// One MCP prompt descriptor, as returned by `prompts/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptInfo {
    /// Prompt name (`review_code`, `summarize`, …).
    pub name: String,
    /// What the prompt is for.
    #[serde(default)]
    pub description: String,
    /// Arguments the prompt accepts (empty when it takes none).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<McpPromptArgument>,
}

struct StdioTransport {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

enum Transport {
    Stdio(Box<StdioTransport>),
    Http {
        client: reqwest::Client,
        url: String,
        headers: Vec<(String, String)>,
        session_id: Option<String>,
    },
}

/// A connected MCP client.
pub struct McpClient {
    transport: Transport,
    next_id: u64,
    server_info: Value,
    protocol_version: String,
}

impl McpClient {
    /// Spawn/connect and perform the MCP initialize handshake.
    pub async fn connect(config: McpTransportConfig) -> Result<Self> {
        let transport = match config {
            McpTransportConfig::Stdio { command, args, env } => {
                let mut cmd = Command::new(&command);
                cmd.args(&args)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true);
                for (k, v) in env {
                    cmd.env(k, v);
                }
                let mut child = cmd.spawn().map_err(|e| {
                    PorcupineError::Protocol(format!("mcp stdio spawn {command}: {e}"))
                })?;
                let stdin = child.stdin.take().ok_or_else(|| {
                    PorcupineError::Protocol("mcp child has no stdin".to_string())
                })?;
                let stdout = child.stdout.take().ok_or_else(|| {
                    PorcupineError::Protocol("mcp child has no stdout".to_string())
                })?;
                Transport::Stdio(Box::new(StdioTransport {
                    child,
                    stdin,
                    stdout: BufReader::new(stdout),
                }))
            }
            McpTransportConfig::Http { url, headers } => {
                let client = reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(60))
                    .build()
                    .map_err(|e| PorcupineError::Protocol(format!("mcp http client: {e}")))?;
                Transport::Http {
                    client,
                    url,
                    headers,
                    session_id: None,
                }
            }
        };
        let mut client = Self {
            transport,
            next_id: 0,
            server_info: Value::Null,
            protocol_version: "2025-03-26".to_string(),
        };
        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {},
                    "clientInfo": {"name": "porcupine-rs", "version": env!("CARGO_PKG_VERSION")}
                }),
            )
            .await?;
        if let Some(v) = init.get("protocolVersion").and_then(|v| v.as_str()) {
            client.protocol_version = v.to_string();
        }
        client.server_info = init.get("serverInfo").cloned().unwrap_or(Value::Null);
        // Send initialized notification; ignore failures for servers that do not require it.
        let _ = client.notify("notifications/initialized", json!({})).await;
        Ok(client)
    }

    pub fn server_info(&self) -> &Value {
        &self.server_info
    }

    pub fn protocol_version(&self) -> &str {
        &self.protocol_version
    }

    /// Discover tools exposed by the server.
    pub async fn list_tools(&mut self) -> Result<Vec<McpToolInfo>> {
        let mut tools = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("tools/list", params).await?;
            if let Some(arr) = result.get("tools").and_then(|v| v.as_array()) {
                for t in arr {
                    let info: McpToolInfo = serde_json::from_value(t.clone()).map_err(|e| {
                        PorcupineError::Protocol(format!("invalid mcp tool descriptor: {e}"))
                    })?;
                    tools.push(info);
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(tools)
    }

    /// Invoke a tool and return the raw MCP result object.
    pub async fn call_tool(&mut self, name: &str, arguments: Value) -> Result<Value> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    /// Convenience: invoke a tool and flatten text content into a string.
    pub async fn call_tool_text(&mut self, name: &str, arguments: Value) -> Result<String> {
        let result = self.call_tool(name, arguments).await?;
        Ok(extract_text(&result))
    }

    /// Discover the resources exposed by the server (`resources/list`).
    ///
    /// Follows `nextCursor` until the server stops paginating, so a paginated
    /// server yields every resource. Works over both transports: it goes
    /// through the same JSON-RPC [`Self::request`] path as `tools/list`.
    pub async fn list_resources(&mut self) -> Result<Vec<McpResourceInfo>> {
        let mut resources = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("resources/list", params).await?;
            if let Some(arr) = result.get("resources").and_then(|v| v.as_array()) {
                for r in arr {
                    let info: McpResourceInfo = serde_json::from_value(r.clone()).map_err(|e| {
                        PorcupineError::Protocol(format!("invalid mcp resource descriptor: {e}"))
                    })?;
                    resources.push(info);
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(resources)
    }

    /// Read a resource by URI and return the raw `resources/read` result.
    ///
    /// The result is `{ "contents": [ { "uri": …, "mimeType": …, "text" |
    /// "blob" } ] }` per the MCP schema; [`extract_resource_text`] (and
    /// [`Self::read_resource_text`]) flattens it into a string.
    pub async fn read_resource(&mut self, uri: &str) -> Result<Value> {
        if uri.trim().is_empty() {
            return Err(PorcupineError::Protocol(
                "resource uri must not be empty".to_string(),
            ));
        }
        self.request("resources/read", json!({"uri": uri})).await
    }

    /// Convenience: read a resource and flatten its contents into a string.
    pub async fn read_resource_text(&mut self, uri: &str) -> Result<String> {
        let result = self.read_resource(uri).await?;
        Ok(extract_resource_text(&result))
    }

    /// Discover the prompts exposed by the server (`prompts/list`).
    pub async fn list_prompts(&mut self) -> Result<Vec<McpPromptInfo>> {
        let mut prompts = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let result = self.request("prompts/list", params).await?;
            if let Some(arr) = result.get("prompts").and_then(|v| v.as_array()) {
                for p in arr {
                    let info: McpPromptInfo = serde_json::from_value(p.clone()).map_err(|e| {
                        PorcupineError::Protocol(format!("invalid mcp prompt descriptor: {e}"))
                    })?;
                    prompts.push(info);
                }
            }
            cursor = result
                .get("nextCursor")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            if cursor.is_none() {
                break;
            }
        }
        Ok(prompts)
    }

    /// Fetch a prompt (`prompts/get`) and return the raw result.
    ///
    /// `arguments` is the prompt's argument object; `None` sends no argument
    /// object at all (valid for prompts that take none).
    pub async fn get_prompt(&mut self, name: &str, arguments: Option<Value>) -> Result<Value> {
        if name.trim().is_empty() {
            return Err(PorcupineError::Protocol(
                "prompt name must not be empty".to_string(),
            ));
        }
        let mut params = json!({"name": name});
        if let Some(args) = arguments {
            if !args.is_null() {
                params["arguments"] = args;
            }
        }
        self.request("prompts/get", params).await
    }

    /// Convenience: fetch a prompt and flatten its messages into a string.
    pub async fn get_prompt_text(
        &mut self,
        name: &str,
        arguments: Option<Value>,
    ) -> Result<String> {
        let result = self.get_prompt(name, arguments).await?;
        Ok(extract_prompt_text(&result))
    }

    pub async fn close(&mut self) -> Result<()> {
        let transport = std::mem::replace(
            &mut self.transport,
            Transport::Http {
                client: reqwest::Client::new(),
                url: String::new(),
                headers: Vec::new(),
                session_id: None,
            },
        );
        if let Transport::Stdio(st) = transport {
            let mut child = st.child;
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let response = match &mut self.transport {
            Transport::Stdio(st) => {
                let stdin = &mut st.stdin;
                let stdout = &mut st.stdout;
                let mut line = serde_json::to_string(&msg)?;
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| PorcupineError::Protocol(format!("mcp stdio write: {e}")))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| PorcupineError::Protocol(format!("mcp stdio flush: {e}")))?;
                loop {
                    let mut buf = String::new();
                    let n = stdout
                        .read_line(&mut buf)
                        .await
                        .map_err(|e| PorcupineError::Protocol(format!("mcp stdio read: {e}")))?;
                    if n == 0 {
                        return Err(PorcupineError::Protocol(
                            "mcp stdio server closed stdout".to_string(),
                        ));
                    }
                    let trimmed = buf.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let value: Value = match serde_json::from_str(trimmed) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if value.get("id").and_then(|v| v.as_u64()) == Some(id) {
                        break value;
                    }
                    // Ignore notifications / responses for other ids.
                }
            }
            Transport::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let mut req = client
                    .post(url.as_str())
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .json(&msg);
                for (k, v) in headers.iter() {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(sid) = session_id.as_deref() {
                    req = req.header("mcp-session-id", sid);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| PorcupineError::Network(format!("mcp http request: {e}")))?;
                if let Some(sid) = resp.headers().get("mcp-session-id") {
                    if let Ok(s) = sid.to_str() {
                        *session_id = Some(s.to_string());
                    }
                }
                let status = resp.status();
                let content_type = resp
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let body = resp
                    .text()
                    .await
                    .map_err(|e| PorcupineError::Network(format!("mcp http body: {e}")))?;
                if !status.is_success() {
                    return Err(PorcupineError::Protocol(format!(
                        "mcp http status {status}: {}",
                        truncate(&body, 300)
                    )));
                }
                if content_type.contains("text/event-stream") {
                    parse_sse_response(&body, id)?
                } else {
                    serde_json::from_str(&body)
                        .map_err(|e| PorcupineError::Protocol(format!("mcp http json: {e}")))?
                }
            }
        };
        extract_rpc_result(response, method)
    }

    async fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &mut self.transport {
            Transport::Stdio(st) => {
                let stdin = &mut st.stdin;
                let mut line = serde_json::to_string(&msg)?;
                line.push('\n');
                stdin
                    .write_all(line.as_bytes())
                    .await
                    .map_err(|e| PorcupineError::Protocol(format!("mcp notify write: {e}")))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| PorcupineError::Protocol(format!("mcp notify flush: {e}")))?;
                Ok(())
            }
            Transport::Http {
                client,
                url,
                headers,
                session_id,
            } => {
                let mut req = client
                    .post(url.as_str())
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .json(&msg);
                for (k, v) in headers.iter() {
                    req = req.header(k.as_str(), v.as_str());
                }
                if let Some(sid) = session_id.as_deref() {
                    req = req.header("mcp-session-id", sid);
                }
                let resp = req
                    .send()
                    .await
                    .map_err(|e| PorcupineError::Network(format!("mcp notify: {e}")))?;
                if let Some(sid) = resp.headers().get("mcp-session-id") {
                    if let Ok(s) = sid.to_str() {
                        *session_id = Some(s.to_string());
                    }
                }
                Ok(())
            }
        }
    }
}

/// Parse an SSE body and pick the JSON-RPC response with the matching id.
pub fn parse_sse_response(body: &str, expected_id: u64) -> Result<Value> {
    let mut last: Option<Value> = None;
    for line in body.lines() {
        let line = line.trim();
        let data = if let Some(rest) = line.strip_prefix("data:") {
            rest.trim()
        } else if line.starts_with('{') {
            line
        } else {
            continue;
        };
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(data) {
            if v.get("id").and_then(|x| x.as_u64()) == Some(expected_id) {
                return Ok(v);
            }
            if v.get("id").is_some() {
                last = Some(v);
            }
        }
    }
    last.ok_or_else(|| PorcupineError::Protocol("mcp sse response missing rpc result".to_string()))
}

fn extract_rpc_result(response: Value, method: &str) -> Result<Value> {
    if let Some(err) = response.get("error") {
        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown mcp error");
        return Err(PorcupineError::Protocol(format!(
            "mcp {method} error: {message}"
        )));
    }
    Ok(response.get("result").cloned().unwrap_or(Value::Null))
}

/// Flatten an MCP `tools/call` result's text content.
pub fn extract_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("content").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if let Some(ty) = item.get("type").and_then(|v| v.as_str()) {
                parts.push(format!("[{ty} content]"));
            }
        }
    }
    if parts.is_empty() {
        if let Some(s) = result.get("structuredContent") {
            return s.to_string();
        }
    }
    parts.join("\n")
}

/// Flatten an MCP `resources/read` result into a string.
///
/// The schema is `{ "contents": [ { "uri", "mimeType", "text" | "blob" } ] }`.
/// Text entries are joined with newlines; a binary (`blob`) entry contributes a
/// short placeholder rather than a base64 wall, since the tool layer has no way
/// to hand a caller raw bytes. A bare JSON payload is used verbatim as a
/// fallback.
pub fn extract_resource_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("contents").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if item.get("blob").is_some() {
                let mime = item
                    .get("mimeType")
                    .or_else(|| item.get("mime_type"))
                    .and_then(|v| v.as_str());
                match mime {
                    Some(m) => parts.push(format!("[binary resource: {m}]")),
                    None => parts.push("[binary resource]".to_string()),
                }
            } else if let Some(ty) = item.get("type").and_then(|v| v.as_str()) {
                parts.push(format!("[{ty} content]"));
            } else {
                parts.push(item.to_string());
            }
        }
    }
    if parts.is_empty() {
        if result.is_string() {
            return result.as_str().unwrap_or_default().to_string();
        }
        if result.is_null() {
            return String::new();
        }
        return result.to_string();
    }
    parts.join("\n")
}

/// Flatten an MCP `prompts/get` result into a string.
///
/// The schema is `{ "description", "messages": [ { "role", "content": {
/// "type": "text", "text": … } } ] }`. Each message is rendered as
/// `role: text`; an image/embedded resource contributes a placeholder.
pub fn extract_prompt_text(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("messages").and_then(|v| v.as_array()) {
        for msg in arr {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = msg.get("content").unwrap_or(&Value::Null);
            // MCP allows a single content block or an array of them.
            let blocks: Vec<&Value> = match content.as_array() {
                Some(items) => items.iter().collect(),
                None => vec![content],
            };
            for block in blocks {
                if let Some(text) = block.get("text").and_then(|v| v.as_str()) {
                    parts.push(format!("{role}: {text}"));
                } else if let Some(ty) = block.get("type").and_then(|v| v.as_str()) {
                    parts.push(format!("{role}: [{ty} content]"));
                } else if block.is_string() {
                    parts.push(format!("{role}: {}", block.as_str().unwrap_or_default()));
                }
            }
        }
    }
    if parts.is_empty() {
        if result.is_string() {
            return result.as_str().unwrap_or_default().to_string();
        }
        if result.is_null() {
            return String::new();
        }
        return result.to_string();
    }
    parts.join("\n")
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!(
            "{}…",
            &s[..s
                .char_indices()
                .take(max)
                .map(|(i, _)| i)
                .last()
                .unwrap_or(0)]
        )
    }
}

// ---------------------------------------------------------------------------
// McpInvoker: let `porcupine_tools::mcp_bridge::McpTool` call back into a
// connected client without creating a dependency cycle.
// ---------------------------------------------------------------------------

/// Shared, `Send + Sync` handle to a connected [`McpClient`].
///
/// `McpClient` is `&mut self` for requests, so the handle serialises calls
/// behind an async mutex. A fresh handle is created per connection and never
/// shared across reconnects, which keeps stale clients out of the registry.
pub struct McpClientHandle {
    client: Mutex<McpClient>,
}

impl McpClientHandle {
    pub fn new(client: McpClient) -> Self {
        Self {
            client: Mutex::new(client),
        }
    }

    /// Server-provided `serverInfo` (from the initialize handshake).
    pub async fn server_info(&self) -> Value {
        self.client.lock().await.server_info().clone()
    }

    /// Negotiated protocol version.
    pub async fn protocol_version(&self) -> String {
        self.client.lock().await.protocol_version().to_string()
    }

    /// Discover the tools the server exposes.
    pub async fn list_tools(&self) -> Result<Vec<McpToolInfo>> {
        self.client.lock().await.list_tools().await
    }

    /// Invoke a tool and flatten its text content.
    pub async fn call_tool_text(&self, tool: &str, arguments: Value) -> Result<String> {
        self.client
            .lock()
            .await
            .call_tool_text(tool, arguments)
            .await
    }

    /// Discover the resources the server exposes (`resources/list`).
    pub async fn list_resources(&self) -> Result<Vec<McpResourceInfo>> {
        self.client.lock().await.list_resources().await
    }

    /// Read a resource by URI, returning the raw `resources/read` result.
    pub async fn read_resource(&self, uri: &str) -> Result<Value> {
        self.client.lock().await.read_resource(uri).await
    }

    /// Read a resource and flatten its contents into a string.
    pub async fn read_resource_text(&self, uri: &str) -> Result<String> {
        self.client.lock().await.read_resource_text(uri).await
    }

    /// Discover the prompts the server exposes (`prompts/list`).
    pub async fn list_prompts(&self) -> Result<Vec<McpPromptInfo>> {
        self.client.lock().await.list_prompts().await
    }

    /// Fetch a prompt, returning the raw `prompts/get` result.
    pub async fn get_prompt(&self, name: &str, arguments: Option<Value>) -> Result<Value> {
        self.client.lock().await.get_prompt(name, arguments).await
    }

    /// Fetch a prompt and flatten its messages into a string.
    pub async fn get_prompt_text(&self, name: &str, arguments: Option<Value>) -> Result<String> {
        self.client
            .lock()
            .await
            .get_prompt_text(name, arguments)
            .await
    }

    /// Terminate the connection.
    pub async fn close(&self) -> Result<()> {
        self.client.lock().await.close().await
    }
}

#[async_trait::async_trait]
impl McpInvoker for McpClientHandle {
    async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value> {
        self.client.lock().await.call_tool(tool, arguments).await
    }
}

/// Map a transport-level resource descriptor into the bridge's flat shape.
fn resource_descriptor(info: &McpResourceInfo) -> McpItemDescriptor {
    McpItemDescriptor {
        id: info.uri.clone(),
        name: info.name.clone(),
        description: info.description.clone(),
        mime_type: info.mime_type.clone(),
        arguments: Vec::new(),
    }
}

/// Map a transport-level prompt descriptor into the bridge's flat shape.
fn prompt_descriptor(info: &McpPromptInfo) -> McpItemDescriptor {
    McpItemDescriptor {
        id: info.name.clone(),
        name: info.name.clone(),
        description: info.description.clone(),
        mime_type: None,
        arguments: info
            .arguments
            .iter()
            .map(|a| McpItemArgument {
                name: a.name.clone(),
                description: a.description.clone(),
                required: a.required,
            })
            .collect(),
    }
}

#[async_trait::async_trait]
impl McpResourceInvoker for McpClientHandle {
    async fn list_resources(&self) -> Result<Vec<McpItemDescriptor>> {
        let resources = self.client.lock().await.list_resources().await?;
        Ok(resources.iter().map(resource_descriptor).collect())
    }

    async fn read_resource(&self, uri: &str) -> Result<Value> {
        self.client.lock().await.read_resource(uri).await
    }

    async fn list_prompts(&self) -> Result<Vec<McpItemDescriptor>> {
        let prompts = self.client.lock().await.list_prompts().await?;
        Ok(prompts.iter().map(prompt_descriptor).collect())
    }

    async fn get_prompt(&self, name: &str, arguments: Option<Value>) -> Result<Value> {
        self.client.lock().await.get_prompt(name, arguments).await
    }
}

// ---------------------------------------------------------------------------
// McpManager
// ---------------------------------------------------------------------------

/// Per-server connection status, suitable for rendering in a `/mcp` listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerStatus {
    /// Configured server name.
    pub name: String,
    /// True when the handshake succeeded and tools were discovered.
    pub connected: bool,
    /// Number of tools contributed to the registry (after the allowlist).
    pub tool_count: usize,
    /// Failure reason; `None` when connected or disabled.
    pub error: Option<String>,
    /// Whether the server was enabled in configuration.
    pub enabled: bool,
    /// Registry-facing tool names contributed by this server.
    pub tools: Vec<String>,
}

impl McpServerStatus {
    /// One-line summary used by `/mcp` output.
    pub fn summary(&self) -> String {
        if !self.enabled {
            return format!("{}: disabled", self.name);
        }
        match &self.error {
            Some(err) => format!("{}: error ({err})", self.name),
            None => format!(
                "{}: connected ({} tool{})",
                self.name,
                self.tool_count,
                if self.tool_count == 1 { "" } else { "s" }
            ),
        }
    }
}

struct McpConnection {
    handle: Arc<McpClientHandle>,
    tools: Vec<Arc<McpTool>>,
    /// The server's configured `allowed_tools`, kept so the aggregated
    /// resource/prompt tools can honour the same fail-closed gating rule.
    allowed_tools: Vec<String>,
}

/// Owns every configured MCP connection plus the tools they contribute.
///
/// Connections are attempted in `McpManager::connect_all`; a failure for one
/// server is recorded in its status and never propagates, so a broken server
/// can never prevent the agent from starting.
#[derive(Default)]
pub struct McpManager {
    connections: BTreeMap<String, McpConnection>,
    statuses: Vec<McpServerStatus>,
    configs: Vec<McpServerConfig>,
}

impl std::fmt::Debug for McpManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpManager")
            .field("statuses", &self.statuses)
            .finish()
    }
}

/// Expand `${VAR}` and `${VAR:-default}` references against the process env.
pub fn expand_env_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            if let Some(end_rel) = input[i + 2..].find('}') {
                let expr = &input[i + 2..i + 2 + end_rel];
                let (var, default) = match expr.split_once(":-") {
                    Some((k, d)) => (k.trim(), Some(d)),
                    None => (expr.trim(), None),
                };
                match std::env::var(var) {
                    Ok(val) if !val.is_empty() => out.push_str(&val),
                    _ => {
                        if let Some(d) = default {
                            out.push_str(d);
                        }
                    }
                }
                i += 2 + end_rel + 1;
                continue;
            }
        }
        if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Load standard `mcp.json` (`{"mcpServers": { ... }}`) entries from
/// `<home>/mcp.json` and, when the workspace is trusted, `<cwd>/.porcupine/mcp.json`.
pub fn load_mcp_json_servers(config: &Config) -> Vec<McpServerConfig> {
    let mut paths = vec![config.home_dir.join("mcp.json")];
    let cwd_str = config.cwd.to_string_lossy().to_string();
    let trusted = config.trusted_projects.iter().any(|p| p == &cwd_str);
    if trusted {
        paths.push(config.cwd.join(".porcupine").join("mcp.json"));
    }
    let mut by_name: BTreeMap<String, McpServerConfig> = BTreeMap::new();
    for path in paths {
        let Ok(raw) = std::fs::read_to_string(&path) else {
            continue;
        };
        let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(servers) = doc.get("mcpServers").and_then(|v| v.as_object()) else {
            continue;
        };
        for (name, spec) in servers {
            let Some(obj) = spec.as_object() else {
                continue;
            };
            let enabled = obj.get("disabled").and_then(|v| v.as_bool()).map(|d| !d).unwrap_or(true);
            let allowed_tools: Vec<String> = obj
                .get("allowedTools")
                .or_else(|| obj.get("allowed_tools"))
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let transport = if let Some(url) = obj.get("url").and_then(|v| v.as_str()) {
                let mut headers = BTreeMap::new();
                if let Some(h) = obj.get("headers").and_then(|v| v.as_object()) {
                    for (k, v) in h {
                        if let Some(s) = v.as_str() {
                            headers.insert(k.clone(), expand_env_vars(s));
                        }
                    }
                }
                McpServerTransport::Http {
                    url: expand_env_vars(url),
                    headers,
                }
            } else if let Some(cmd) = obj.get("command").and_then(|v| v.as_str()) {
                let args = obj
                    .get("args")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(expand_env_vars))
                            .collect()
                    })
                    .unwrap_or_default();
                let mut env = BTreeMap::new();
                if let Some(e) = obj.get("env").and_then(|v| v.as_object()) {
                    for (k, v) in e {
                        if let Some(s) = v.as_str() {
                            env.insert(k.clone(), expand_env_vars(s));
                        }
                    }
                }
                McpServerTransport::Stdio {
                    command: expand_env_vars(cmd),
                    args,
                    env,
                }
            } else {
                continue;
            };
            by_name.insert(
                name.clone(),
                McpServerConfig {
                    name: name.clone(),
                    transport,
                    enabled,
                    allowed_tools,
                },
            );
        }
    }
    by_name.into_values().collect()
}

impl McpManager {
    /// A manager with no connections (and no configured servers).
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect every enabled server from `config.mcp_servers` plus any
    /// layered `mcp.json` entries (settings take precedence on name collision).
    ///
    /// Never fails: per-server problems are reported through
    /// [`McpManager::statuses`] and contribute zero tools.
    pub async fn connect_all(config: &Config) -> Self {
        let mut merged = config.mcp_servers.clone();
        for extra in load_mcp_json_servers(config) {
            if !merged.iter().any(|s| s.name == extra.name) {
                merged.push(extra);
            }
        }
        let mut manager = Self {
            connections: BTreeMap::new(),
            statuses: Vec::new(),
            configs: merged.clone(),
        };
        // Connect all enabled MCP servers concurrently instead of serially so
        // slow stdio/HTTP servers don't stack startup latency.
        let results = futures_util::future::join_all(merged.iter().map(|server| async move {
            if !server.enabled {
                return (server.name.clone(), None, None);
            }
            match McpManager::establish_standalone(server).await {
                Ok(conn) => (server.name.clone(), Some(conn), None),
                Err(err) => (server.name.clone(), None, Some(err)),
            }
        }))
        .await;
        for (server, (_name, conn_opt, err_opt)) in merged.iter().zip(results) {
            if !server.enabled {
                manager.statuses.push(McpServerStatus {
                    name: server.name.clone(),
                    connected: false,
                    tool_count: 0,
                    error: None,
                    enabled: false,
                    tools: Vec::new(),
                });
            } else if let Some(conn) = conn_opt {
                let tools: Vec<String> = conn.tools.iter().map(|t| t.name().to_string()).collect();
                let count = tools.len();
                manager.connections.insert(server.name.clone(), conn);
                manager.statuses.push(McpServerStatus {
                    name: server.name.clone(),
                    connected: true,
                    tool_count: count,
                    error: None,
                    enabled: true,
                    tools,
                });
            } else if let Some(err) = err_opt {
                tracing::warn!(
                    server = %server.name,
                    error = %err,
                    "mcp server failed to connect; registering no tools for it"
                );
                manager.statuses.push(McpServerStatus {
                    name: server.name.clone(),
                    connected: false,
                    tool_count: 0,
                    error: Some(err.to_string()),
                    enabled: true,
                    tools: Vec::new(),
                });
            }
        }
        manager
    }

    async fn establish_standalone(server: &McpServerConfig) -> Result<McpConnection> {
        let tmp = Self::default();
        tmp.establish(server).await
    }

    /// Connect a single server; records a status entry either way.
    async fn connect_one(&mut self, server: &McpServerConfig) {
        if !server.enabled {
            self.statuses.push(McpServerStatus {
                name: server.name.clone(),
                connected: false,
                tool_count: 0,
                error: None,
                enabled: false,
                tools: Vec::new(),
            });
            return;
        }
        match self.establish(server).await {
            Ok(conn) => {
                let tools: Vec<String> = conn.tools.iter().map(|t| t.name().to_string()).collect();
                let count = tools.len();
                self.connections.insert(server.name.clone(), conn);
                self.statuses.push(McpServerStatus {
                    name: server.name.clone(),
                    connected: true,
                    tool_count: count,
                    error: None,
                    enabled: true,
                    tools,
                });
            }
            Err(err) => {
                tracing::warn!(
                    server = %server.name,
                    error = %err,
                    "mcp server failed to connect; registering no tools for it"
                );
                self.statuses.push(McpServerStatus {
                    name: server.name.clone(),
                    connected: false,
                    tool_count: 0,
                    error: Some(err.to_string()),
                    enabled: true,
                    tools: Vec::new(),
                });
            }
        }
    }

    /// Perform the handshake, discover tools and wrap the allowlisted ones.
    async fn establish(&self, server: &McpServerConfig) -> Result<McpConnection> {
        let transport = transport_config(&server.transport);
        let mut client = McpClient::connect(transport).await?;
        let discovered = client.list_tools().await?;
        let handle = Arc::new(McpClientHandle::new(client));
        let mut tools = Vec::new();
        for info in discovered {
            if !tool_allowed(&server.allowed_tools, &info.name) {
                tracing::debug!(
                    server = %server.name,
                    tool = %info.name,
                    "mcp tool skipped (not in allowlist)"
                );
                continue;
            }
            let read_only = annotations_read_only(&info.annotations);
            let tool = McpTool::new(
                server.name.clone(),
                info.name.clone(),
                info.description.clone(),
                info.input_schema.clone(),
                read_only,
                server.allowed_tools.clone(),
                handle.clone(),
            );
            tools.push(Arc::new(tool));
        }
        Ok(McpConnection {
            handle,
            tools,
            allowed_tools: server.allowed_tools.clone(),
        })
    }

    /// Status for every configured server, in configuration order.
    pub fn statuses(&self) -> Vec<McpServerStatus> {
        self.statuses.clone()
    }

    /// Status for a single server by name.
    pub fn status(&self, name: &str) -> Option<McpServerStatus> {
        self.statuses.iter().find(|s| s.name == name).cloned()
    }

    /// True when at least one server connected.
    pub fn has_connections(&self) -> bool {
        !self.connections.is_empty()
    }

    /// Registry-facing names of every currently bridged tool.
    pub fn tool_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .connections
            .values()
            .flat_map(|c| c.tools.iter().map(|t| t.name().to_string()))
            .collect();
        names.sort();
        names
    }

    /// Registry names of the bridged resource/prompt tools.
    ///
    /// The four names (`mcp_list_resources`, `mcp_read_resource`,
    /// `mcp_list_prompts`, `mcp_get_prompt`) are registry-global: they appear
    /// once, whenever at least one server is connected.
    pub fn resource_tool_names(&self) -> Vec<String> {
        if self.connections.is_empty() {
            return Vec::new();
        }
        porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    /// The four bridged resource/prompt tools over the connected servers.
    ///
    /// Empty when nothing is connected: fail-closed, a registry with no MCP
    /// server never advertises resource access.
    pub fn resource_tools(&self) -> Vec<Arc<dyn porcupine_core::ToolTrait>> {
        if self.connections.is_empty() {
            return Vec::new();
        }
        let servers: Vec<Arc<McpServerResources>> = self
            .connections
            .iter()
            .map(|(name, conn)| {
                Arc::new(McpServerResources {
                    server: name.clone(),
                    invoker: conn.handle.clone() as Arc<dyn McpResourceInvoker>,
                    allowed_tools: conn.allowed_tools.clone(),
                })
            })
            .collect();
        let shared = Arc::new(McpResourceTools::new(servers));
        shared.tools()
    }

    /// The bridged tools as `ToolTrait` objects, ready for registration.
    ///
    /// Includes the four aggregated resource/prompt tools (once) whenever at
    /// least one server connected, and every allowlisted `mcp_<server>_<tool>`.
    pub fn tools(&self) -> Vec<Arc<dyn porcupine_core::ToolTrait>> {
        let mut tools: Vec<Arc<dyn porcupine_core::ToolTrait>> = self
            .connections
            .values()
            .flat_map(|c| c.tools.iter().cloned())
            .map(|t| t as Arc<dyn porcupine_core::ToolTrait>)
            .collect();
        tools.extend(self.resource_tools());
        tools.sort_by_key(|t| t.definition().name);
        tools
    }

    /// Register every bridged tool into `registry` under `mcp_<server>_<tool>`.
    ///
    /// `ToolRegistry::register` replaces by name, so calling this repeatedly is
    /// idempotent. Returns the names that were registered.
    pub fn register_into(&self, registry: &mut ToolRegistry) -> Vec<String> {
        let mut registered = Vec::new();
        for tool in self.tools() {
            registered.push(tool.definition().name);
            registry.register(tool);
        }
        registered.sort();
        registered
    }

    /// Reconnect every configured server from scratch and re-register.
    ///
    /// Existing connections are closed first. Returns the number of tools
    /// registered after the reload. A server that fails to reconnect simply
    /// loses its tools (fail-closed).
    pub async fn reload(&mut self, registry: &mut ToolRegistry) -> usize {
        let previous: Vec<McpConnection> = std::mem::take(&mut self.connections)
            .into_values()
            .collect();
        for conn in &previous {
            let _ = conn.handle.close().await;
        }
        self.statuses.clear();
        let configs = self.configs.clone();
        for server in &configs {
            self.connect_one(server).await;
        }
        let registered = self.register_into(registry);
        registered.len()
    }

    /// Close every connection. Tools already registered stay in the registry
    /// until a fresh `register_into` overwrites them.
    pub async fn shutdown(&mut self) {
        let conns: Vec<McpConnection> = std::mem::take(&mut self.connections)
            .into_values()
            .collect();
        for conn in &conns {
            let _ = conn.handle.close().await;
        }
    }
}

/// Translate the serialisable config transport into the client's transport.
fn transport_config(transport: &McpServerTransport) -> McpTransportConfig {
    match transport {
        McpServerTransport::Stdio { command, args, env } => McpTransportConfig::Stdio {
            command: command.clone(),
            args: args.clone(),
            env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        },
        McpServerTransport::Http { url, headers } => McpTransportConfig::Http {
            url: url.clone(),
            headers: headers
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sse_response_matching_id() {
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"echo\"}]}}\n\n";
        let v = parse_sse_response(body, 2).unwrap();
        assert_eq!(v["result"]["tools"][0]["name"], "echo");
    }

    #[tokio::test]
    async fn client_lists_and_reads_resources_over_stdio() {
        let mut client = McpClient::connect(McpTransportConfig::Stdio {
            command: "python3".to_string(),
            args: vec!["-u".to_string(), mock_script()],
            env: Vec::new(),
        })
        .await
        .expect("connect");

        let resources = client.list_resources().await.expect("resources/list");
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0].uri, "file:///mock/readme.md");
        assert_eq!(resources[0].name, "readme.md");
        assert_eq!(resources[0].description, "Mock readme resource");
        assert_eq!(resources[0].mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(resources[1].uri, "file:///mock/data.bin");

        let raw = client
            .read_resource("file:///mock/readme.md")
            .await
            .expect("resources/read");
        assert_eq!(raw["contents"][0]["text"], "# Mock readme\nhello resource");
        assert_eq!(extract_resource_text(&raw), "# Mock readme\nhello resource");
        assert_eq!(
            client
                .read_resource_text("file:///mock/data.bin")
                .await
                .expect("binary resource"),
            "[binary resource: application/octet-stream]"
        );

        // An unknown URI is a protocol error carrying the server's message.
        let err = client
            .read_resource("file:///nope")
            .await
            .expect_err("unknown resource");
        assert!(err.to_string().contains("unknown resource uri"), "{err}");
        // An empty URI is rejected before any I/O.
        let err = client.read_resource("  ").await.expect_err("empty uri");
        assert!(err.to_string().contains("uri"), "{err}");
        client.close().await.expect("close");
    }

    #[tokio::test]
    async fn client_lists_and_gets_prompts_over_stdio() {
        let mut client = McpClient::connect(McpTransportConfig::Stdio {
            command: "python3".to_string(),
            args: vec!["-u".to_string(), mock_script()],
            env: Vec::new(),
        })
        .await
        .expect("connect");

        let prompts = client.list_prompts().await.expect("prompts/list");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].name, "summarize");
        assert_eq!(prompts[0].description, "Summarize text");
        assert_eq!(prompts[0].arguments.len(), 1);
        assert_eq!(prompts[0].arguments[0].name, "text");
        assert!(prompts[0].arguments[0].required);

        let raw = client
            .get_prompt("summarize", Some(json!({"text": "hi"})))
            .await
            .expect("prompts/get");
        assert_eq!(raw["messages"][0]["content"]["text"], "summarize: hi");
        assert_eq!(extract_prompt_text(&raw), "user: summarize: hi");

        // No arguments object at all is accepted too.
        let text = client
            .get_prompt_text("summarize", None)
            .await
            .expect("no args");
        assert_eq!(text, "user: summarize: ");

        let err = client
            .get_prompt("nope", None)
            .await
            .expect_err("unknown prompt");
        assert!(err.to_string().contains("unknown prompt"), "{err}");
        let err = client.get_prompt(" ", None).await.expect_err("empty name");
        assert!(err.to_string().contains("prompt name"), "{err}");
        client.close().await.expect("close");
    }

    #[test]
    fn resource_and_prompt_info_serde_is_packet_friendly() {
        let resource = McpResourceInfo {
            uri: "file:///a".to_string(),
            name: "a".to_string(),
            description: "desc".to_string(),
            mime_type: Some("text/plain".to_string()),
        };
        let json = serde_json::to_string(&resource).expect("ser");
        assert!(json.contains("\"mimeType\":\"text/plain\""), "{json}");
        let back: McpResourceInfo = serde_json::from_str(&json).expect("de");
        assert_eq!(back, resource);
        // The snake_case alias and an absent mime type both parse.
        let parsed: McpResourceInfo =
            serde_json::from_str(r#"{"uri":"u","name":"n","mime_type":"x/y"}"#).expect("alias");
        assert_eq!(parsed.mime_type.as_deref(), Some("x/y"));
        let bare: McpResourceInfo = serde_json::from_str(r#"{"uri":"u"}"#).expect("bare");
        assert_eq!(bare.mime_type, None);
        assert!(bare.description.is_empty());

        let prompt = McpPromptInfo {
            name: "p".to_string(),
            description: "what".to_string(),
            arguments: vec![McpPromptArgument {
                name: "a".to_string(),
                description: "an arg".to_string(),
                required: true,
            }],
        };
        let back: McpPromptInfo =
            serde_json::from_str(&serde_json::to_string(&prompt).expect("ser")).expect("de");
        assert_eq!(back, prompt);
        // A prompt with no arguments parses and omits the field on the wire.
        let bare: McpPromptInfo = serde_json::from_str(r#"{"name":"p"}"#).expect("bare prompt");
        assert!(bare.arguments.is_empty());
        assert!(!serde_json::to_string(&bare).unwrap().contains("arguments"));
    }

    #[test]
    fn extractors_handle_missing_and_odd_shapes() {
        assert_eq!(extract_resource_text(&Value::Null), "");
        assert_eq!(extract_resource_text(&json!("bare")), "bare");
        assert_eq!(
            extract_resource_text(&json!({"contents": [{"blob": "AA=="}]})),
            "[binary resource]"
        );
        assert_eq!(extract_prompt_text(&Value::Null), "");
        assert_eq!(extract_prompt_text(&json!("bare")), "bare");
        assert_eq!(
            extract_prompt_text(&json!({
                "messages": [{"role": "assistant", "content": {"type": "image"}}]
            })),
            "assistant: [image content]"
        );
    }

    #[test]
    fn extracts_text_content() {
        let result = json!({"content": [{"type": "text", "text": "hello"}, {"type": "text", "text": "world"}]});
        assert_eq!(extract_text(&result), "hello\nworld");
    }

    // ------------------------------------------------------------------
    // McpManager end-to-end tests against the mock stdio MCP server.
    // ------------------------------------------------------------------

    fn mock_script() -> String {
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/mock_mcp.py").to_string()
    }

    fn stdio_server(name: &str, allowed_tools: &[&str]) -> McpServerConfig {
        McpServerConfig {
            name: name.to_string(),
            transport: McpServerTransport::Stdio {
                command: "python3".to_string(),
                args: vec!["-u".to_string(), mock_script()],
                env: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: allowed_tools.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn config_with(servers: Vec<McpServerConfig>) -> Config {
        Config {
            mcp_servers: servers,
            ..Config::default()
        }
    }

    fn tool_ctx() -> porcupine_core::ToolContext {
        porcupine_core::ToolContext::new("mcp-test", std::path::Path::new("."))
    }

    /// The registry-facing names a manager is expected to contribute: the four
    /// aggregated resource/prompt tools plus `bridged`, sorted.
    fn expected_tool_names(bridged: Vec<&str>) -> Vec<String> {
        let mut names: Vec<String> = bridged.into_iter().map(str::to_string).collect();
        names.extend(
            porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES
                .iter()
                .map(|s| (*s).to_string()),
        );
        names.sort();
        names
    }

    #[tokio::test]
    async fn connect_all_reports_connected_and_discovers_tools() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let statuses = manager.statuses();
        assert_eq!(statuses.len(), 1);
        let status = &statuses[0];
        assert_eq!(status.name, "mock");
        assert!(status.connected, "{:?}", status);
        assert_eq!(status.error, None);
        assert!(status.enabled);
        assert_eq!(status.tool_count, 1);
        assert_eq!(status.tools, vec!["mcp_mock_echo".to_string()]);
        assert!(status.summary().contains("connected"));
        assert!(manager.has_connections());
        assert_eq!(manager.tool_names(), vec!["mcp_mock_echo".to_string()]);
        assert!(manager.status("mock").is_some());
        assert!(manager.status("nope").is_none());
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn registered_tools_are_named_and_schema_preserved() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        let registered = manager.register_into(&mut registry);
        assert_eq!(registered, expected_tool_names(vec!["mcp_mock_echo"]));
        for name in porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES {
            assert!(registry.contains(name), "missing {name}");
        }
        assert!(registry.contains("mcp_mock_echo"));

        let def = registry
            .definitions()
            .into_iter()
            .find(|d| d.name == "mcp_mock_echo")
            .expect("definition");
        assert_eq!(def.category, "mcp");
        assert_eq!(def.description, "Echo text back");
        assert_eq!(
            def.parameters["properties"]["text"]["type"],
            serde_json::json!("string")
        );
        assert_eq!(def.parameters["required"], serde_json::json!(["text"]));
        // Unknown annotations => mutating (confirmation stays in force).
        assert_eq!(def.risk, porcupine_core::ToolRisk::Mutating);
    }

    #[tokio::test]
    async fn registered_mcp_tool_executes_end_to_end() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let ctx = tool_ctx();
        let out = registry
            .execute("mcp_mock_echo", serde_json::json!({"text": "hi"}), &ctx)
            .await
            .expect("execute mcp tool");
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "echo: hi");
        let meta = out.metadata.expect("metadata");
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["mcp_tool"], "echo");
    }

    #[tokio::test]
    async fn allowlist_blocks_non_listed_tools() {
        let cfg = config_with(vec![stdio_server("mock", &["not_echo"])]);
        let manager = McpManager::connect_all(&cfg).await;
        let status = manager.status("mock").expect("status");
        assert!(status.connected, "{:?}", status);
        assert_eq!(status.tool_count, 0, "no allowlisted tools were discovered");
        assert!(status.tools.is_empty());
        assert!(manager.tool_names().is_empty());

        let mut registry = ToolRegistry::core();
        let registered = manager.register_into(&mut registry);
        // The four resource/prompt tools are registry-global and appear once
        // per manager; the blocked tool itself never registers.
        assert_eq!(registered, expected_tool_names(Vec::new()));
        assert!(!registry.contains("mcp_mock_echo"));
        let err = registry
            .execute("mcp_mock_echo", serde_json::json!({}), &tool_ctx())
            .await
            .unwrap_err();
        assert!(
            matches!(err, PorcupineError::ToolNotFound(_)),
            "unexpected: {err}"
        );
    }

    #[tokio::test]
    async fn allowlist_lets_listed_tool_through() {
        let cfg = config_with(vec![stdio_server("mock", &["echo"])]);
        let manager = McpManager::connect_all(&cfg).await;
        assert_eq!(manager.tool_names(), vec!["mcp_mock_echo".to_string()]);
        let mut registry = ToolRegistry::core();
        assert_eq!(
            manager.register_into(&mut registry),
            expected_tool_names(vec!["mcp_mock_echo"])
        );
        let out = registry
            .execute(
                "mcp_mock_echo",
                serde_json::json!({"text": "allowed"}),
                &tool_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(out.content, "echo: allowed");
    }

    #[tokio::test]
    async fn disabled_server_is_skipped_and_contributes_nothing() {
        let mut server = stdio_server("off", &[]);
        server.enabled = false;
        let cfg = config_with(vec![server]);
        let manager = McpManager::connect_all(&cfg).await;
        let status = manager.status("off").expect("status for disabled server");
        assert!(!status.connected);
        assert!(!status.enabled);
        assert_eq!(status.tool_count, 0);
        assert_eq!(status.error, None);
        assert!(status.summary().contains("disabled"));
        assert!(!manager.has_connections());
        assert!(manager.tool_names().is_empty());

        let mut registry = ToolRegistry::core();
        assert!(manager.register_into(&mut registry).is_empty());
        assert!(!registry.contains("mcp_off_echo"));
    }

    #[tokio::test]
    async fn failing_server_yields_error_status_and_registers_nothing() {
        let broken = McpServerConfig {
            name: "broken".to_string(),
            transport: McpServerTransport::Stdio {
                command: "/definitely/not/a/real/binary-porcupine".to_string(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
        };
        // One broken and one healthy server: the healthy one must still work.
        let cfg = config_with(vec![broken, stdio_server("mock", &[])]);
        let manager = McpManager::connect_all(&cfg).await;
        let statuses = manager.statuses();
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].name, "broken");
        assert!(!statuses[0].connected);
        assert!(statuses[0].enabled);
        assert_eq!(statuses[0].tool_count, 0);
        assert!(statuses[0].tools.is_empty());
        let err = statuses[0].error.clone().expect("error message");
        assert!(err.contains("mcp stdio spawn"), "unexpected error: {err}");
        assert!(statuses[0].summary().contains("error"));

        assert_eq!(statuses[1].name, "mock");
        assert!(statuses[1].connected);
        assert_eq!(statuses[1].tool_count, 1);

        let mut registry = ToolRegistry::core();
        let registered = manager.register_into(&mut registry);
        assert_eq!(
            registered,
            expected_tool_names(vec!["mcp_mock_echo"]),
            "only the healthy server contributes"
        );
        assert!(!registry.contains("mcp_broken_anything"));
    }

    #[tokio::test]
    async fn reload_reconnects_and_reregisters_idempotently() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        let expected = expected_tool_names(vec!["mcp_mock_echo"]);
        assert_eq!(manager.register_into(&mut registry), expected);
        let first = registry
            .execute(
                "mcp_mock_echo",
                serde_json::json!({"text": "before"}),
                &tool_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(first.content, "echo: before");

        let count = manager.reload(&mut registry).await;
        assert_eq!(count, expected.len());
        assert_eq!(manager.statuses().len(), 1);
        assert!(manager.statuses()[0].connected);
        let after = registry
            .execute(
                "mcp_mock_echo",
                serde_json::json!({"text": "after"}),
                &tool_ctx(),
            )
            .await
            .unwrap();
        assert_eq!(after.content, "echo: after");
        // Core tools survive the reload untouched.
        assert!(registry.contains("read"));
        manager.shutdown().await;
    }

    // ------------------------------------------------------------------
    // Resources & prompts end-to-end
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn resource_and_prompt_tools_register_once_per_manager() {
        // Two servers: the four aggregated tools still appear exactly once.
        let cfg = config_with(vec![stdio_server("mock", &[]), stdio_server("mock2", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        assert_eq!(manager.connections.len(), 2, "two servers connected");
        let registry_names = manager
            .tools()
            .iter()
            .map(|t| t.definition().name)
            .collect::<Vec<_>>();
        for name in porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES {
            assert_eq!(
                registry_names
                    .iter()
                    .filter(|n| n.as_str() == *name)
                    .count(),
                1,
                "{name} must appear exactly once, got {registry_names:?}"
            );
        }
        assert_eq!(manager.resource_tool_names().len(), 4);

        let mut registry = ToolRegistry::core();
        let registered = manager.register_into(&mut registry);
        assert_eq!(
            registered,
            expected_tool_names(vec!["mcp_mock_echo", "mcp_mock2_echo"]),
            "each server contributes its own bridged tool; the four aggregated \
             resource/prompt tools appear once"
        );
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn resource_and_prompt_tools_have_schemas_and_read_only_risk() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let defs = registry.definitions();
        let by_name = |name: &str| {
            defs.iter()
                .find(|d| d.name == name)
                .unwrap_or_else(|| panic!("missing definition for {name}"))
                .clone()
        };
        let list = by_name("mcp_list_resources");
        assert_eq!(list.category, "mcp");
        assert_eq!(list.risk, porcupine_core::ToolRisk::ReadOnly);
        assert_eq!(list.parameters["type"], serde_json::json!("object"));
        assert_eq!(
            list.parameters["properties"]["server"]["type"],
            serde_json::json!("string")
        );

        let read = by_name("mcp_read_resource");
        assert_eq!(read.risk, porcupine_core::ToolRisk::ReadOnly);
        assert_eq!(read.parameters["required"], serde_json::json!(["uri"]));

        let prompts = by_name("mcp_list_prompts");
        assert_eq!(prompts.risk, porcupine_core::ToolRisk::ReadOnly);
        assert!(prompts.parameters["properties"]["server"].is_object());

        let get = by_name("mcp_get_prompt");
        assert_eq!(get.risk, porcupine_core::ToolRisk::ReadOnly);
        assert_eq!(get.parameters["required"], serde_json::json!(["name"]));
        assert_eq!(
            get.parameters["properties"]["arguments"]["type"],
            serde_json::json!("object")
        );
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn list_resources_and_read_resource_execute_end_to_end() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let ctx = tool_ctx();

        // resources/list aggregated across servers.
        let out = registry
            .execute("mcp_list_resources", serde_json::json!({}), &ctx)
            .await
            .expect("list resources");
        assert!(!out.is_error, "{}", out.content);
        let payload: Value = serde_json::from_str(&out.content).expect("json payload");
        let resources = payload["resources"].as_array().expect("resources array");
        assert_eq!(resources.len(), 2);
        let readme = resources
            .iter()
            .find(|r| r["uri"] == "file:///mock/readme.md")
            .expect("readme resource");
        assert_eq!(readme["server"], "mock");
        assert_eq!(readme["name"], "readme.md");
        assert_eq!(readme["mime_type"], "text/markdown");
        assert_eq!(readme["description"], "Mock readme resource");
        let meta = out.metadata.expect("metadata");
        assert_eq!(meta["count"], 2);
        assert_eq!(meta["mcp_servers"], serde_json::json!(["mock"]));

        // Server filter: a name that does not exist yields an error, not a panic.
        let filtered = registry
            .execute(
                "mcp_list_resources",
                serde_json::json!({"server": "nope"}),
                &ctx,
            )
            .await
            .expect("filtered list");
        assert!(filtered.is_error);
        assert!(filtered.content.contains("nope"), "{}", filtered.content);

        // resources/read on a text resource.
        let read = registry
            .execute(
                "mcp_read_resource",
                serde_json::json!({"uri": "file:///mock/readme.md"}),
                &ctx,
            )
            .await
            .expect("read resource");
        assert!(!read.is_error, "{}", read.content);
        assert_eq!(read.content, "# Mock readme\nhello resource");
        let meta = read.metadata.expect("metadata");
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["uri"], "file:///mock/readme.md");

        // A binary resource is described, not dumped as base64.
        let blob = registry
            .execute(
                "mcp_read_resource",
                serde_json::json!({"uri": "file:///mock/data.bin"}),
                &ctx,
            )
            .await
            .expect("read blob resource");
        assert!(!blob.is_error, "{}", blob.content);
        assert_eq!(blob.content, "[binary resource: application/octet-stream]");

        // Unknown URI -> server error surfaces as a tool error.
        let bad = registry
            .execute(
                "mcp_read_resource",
                serde_json::json!({"uri": "file:///nope"}),
                &ctx,
            )
            .await
            .expect("unknown resource");
        assert!(bad.is_error);
        assert!(
            bad.content.contains("unknown resource uri"),
            "{}",
            bad.content
        );

        // Missing required argument -> a clear tool error, no server call.
        let missing = registry
            .execute("mcp_read_resource", serde_json::json!({}), &ctx)
            .await
            .expect("missing uri");
        assert!(missing.is_error);
        assert!(missing.content.contains("uri"), "{}", missing.content);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn list_prompts_and_get_prompt_execute_end_to_end() {
        let cfg = config_with(vec![stdio_server("mock", &[])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let ctx = tool_ctx();

        let out = registry
            .execute("mcp_list_prompts", serde_json::json!({}), &ctx)
            .await
            .expect("list prompts");
        assert!(!out.is_error, "{}", out.content);
        let payload: Value = serde_json::from_str(&out.content).expect("json payload");
        let prompts = payload["prompts"].as_array().expect("prompts array");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["server"], "mock");
        assert_eq!(prompts[0]["name"], "summarize");
        assert_eq!(prompts[0]["description"], "Summarize text");
        assert_eq!(prompts[0]["arguments"][0]["name"], "text");
        assert_eq!(prompts[0]["arguments"][0]["required"], true);

        // prompts/get with arguments.
        let got = registry
            .execute(
                "mcp_get_prompt",
                serde_json::json!({"name": "summarize", "arguments": {"text": "hello"}}),
                &ctx,
            )
            .await
            .expect("get prompt");
        assert!(!got.is_error, "{}", got.content);
        assert_eq!(got.content, "user: summarize: hello");
        let meta = got.metadata.expect("metadata");
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["prompt"], "summarize");

        // Unknown prompt -> tool error carrying the server message.
        let bad = registry
            .execute("mcp_get_prompt", serde_json::json!({"name": "nope"}), &ctx)
            .await
            .expect("unknown prompt");
        assert!(bad.is_error);
        assert!(bad.content.contains("unknown prompt"), "{}", bad.content);

        // Non-object `arguments` is rejected before any server call.
        let bad_args = registry
            .execute(
                "mcp_get_prompt",
                serde_json::json!({"name": "summarize", "arguments": "not-an-object"}),
                &ctx,
            )
            .await
            .expect("bad arguments");
        assert!(bad_args.is_error);
        assert!(
            bad_args.content.contains("JSON object"),
            "{}",
            bad_args.content
        );
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn resource_tools_fail_closed_when_no_server_connected() {
        // A disabled server contributes nothing: not even the four aggregated
        // resource/prompt tools.
        let mut server = stdio_server("off", &[]);
        server.enabled = false;
        let cfg = config_with(vec![server]);
        let manager = McpManager::connect_all(&cfg).await;
        assert!(manager.resource_tool_names().is_empty());
        assert!(manager.resource_tools().is_empty());
        assert!(manager.tools().is_empty());

        let mut registry = ToolRegistry::core();
        assert!(manager.register_into(&mut registry).is_empty());
        for name in porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES {
            assert!(!registry.contains(name), "{name} must not register");
        }

        // A server that cannot be spawned likewise registers nothing.
        let broken = McpServerConfig {
            name: "broken".to_string(),
            transport: McpServerTransport::Stdio {
                command: "/definitely/not/a/real/binary-porcupine".to_string(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
        };
        let manager = McpManager::connect_all(&config_with(vec![broken])).await;
        assert!(!manager.has_connections());
        let mut registry = ToolRegistry::core();
        assert!(manager.register_into(&mut registry).is_empty());
        for name in porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES {
            assert!(!registry.contains(name), "{name} must not register");
        }
    }

    #[tokio::test]
    async fn allowlisted_server_gates_its_resources_and_prompts_fail_closed() {
        // `allowed_tools` is non-empty: the server is "tools only". Its tools
        // are gated by the list and its resources/prompts are gated off
        // entirely, so a restricted server gains no second, ungated path.
        let cfg = config_with(vec![stdio_server("mock", &["echo"])]);
        let mut manager = McpManager::connect_all(&cfg).await;
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let ctx = tool_ctx();

        // The allowlisted tool still works.
        let echo = registry
            .execute(
                "mcp_mock_echo",
                serde_json::json!({"text": "still here"}),
                &ctx,
            )
            .await
            .expect("echo");
        assert_eq!(echo.content, "echo: still here");

        // Resources are gated off with a message naming the server.
        let listed = registry
            .execute("mcp_list_resources", serde_json::json!({}), &ctx)
            .await
            .expect("gated list");
        assert!(listed.is_error, "{}", listed.content);
        assert!(listed.content.contains("allowlist"), "{}", listed.content);
        let meta = listed.metadata.expect("metadata");
        assert_eq!(meta["gated_servers"], serde_json::json!(["mock"]));

        // Explicitly asking for that server is gated too.
        let read = registry
            .execute(
                "mcp_read_resource",
                serde_json::json!({"uri": "file:///mock/readme.md", "server": "mock"}),
                &ctx,
            )
            .await
            .expect("gated read");
        assert!(read.is_error, "{}", read.content);
        assert!(read.content.contains("allowlist"), "{}", read.content);

        let prompts = registry
            .execute("mcp_list_prompts", serde_json::json!({}), &ctx)
            .await
            .expect("gated prompts");
        assert!(prompts.is_error, "{}", prompts.content);
        let got = registry
            .execute(
                "mcp_get_prompt",
                serde_json::json!({"name": "summarize"}),
                &ctx,
            )
            .await
            .expect("gated get prompt");
        assert!(got.is_error, "{}", got.content);
        manager.shutdown().await;
    }

    #[tokio::test]
    async fn resource_listing_is_fail_soft_for_a_server_without_the_capability() {
        // The HTTP mock only implements tools; resources/prompts raise
        // `method not found`. One capable server must still answer.
        let broken = McpServerConfig {
            name: "broken".to_string(),
            transport: McpServerTransport::Stdio {
                command: "/definitely/not/a/real/binary-porcupine".to_string(),
                args: Vec::new(),
                env: BTreeMap::new(),
            },
            enabled: true,
            allowed_tools: Vec::new(),
        };
        let cfg = config_with(vec![broken, stdio_server("mock", &[])]);
        let manager = McpManager::connect_all(&cfg).await;
        // Only the healthy server is connected, so the aggregated tools see it.
        assert_eq!(
            manager.resource_tool_names(),
            porcupine_tools::mcp_bridge::MCP_RESOURCE_TOOL_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>()
        );
        let mut registry = ToolRegistry::core();
        manager.register_into(&mut registry);
        let out = registry
            .execute("mcp_list_resources", serde_json::json!({}), &tool_ctx())
            .await
            .expect("list");
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.expect("metadata");
        assert_eq!(meta["mcp_servers"], serde_json::json!(["mock"]));
    }

    #[tokio::test]
    async fn empty_config_produces_no_statuses() {
        let cfg = Config::default();
        let manager = McpManager::connect_all(&cfg).await;
        assert!(manager.statuses().is_empty());
        assert!(!manager.has_connections());
        assert!(manager.tool_names().is_empty());
    }

    #[test]
    fn transport_config_maps_stdio_and_http() {
        let mut env = BTreeMap::new();
        env.insert("K".to_string(), "V".to_string());
        let stdio = transport_config(&McpServerTransport::Stdio {
            command: "cmd".to_string(),
            args: vec!["a".to_string()],
            env,
        });
        match stdio {
            McpTransportConfig::Stdio { command, args, env } => {
                assert_eq!(command, "cmd");
                assert_eq!(args, vec!["a".to_string()]);
                assert_eq!(env, vec![("K".to_string(), "V".to_string())]);
            }
            other => panic!("unexpected: {other:?}"),
        }

        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer t".to_string());
        let http = transport_config(&McpServerTransport::Http {
            url: "http://localhost:1/mcp".to_string(),
            headers,
        });
        match http {
            McpTransportConfig::Http { url, headers } => {
                assert_eq!(url, "http://localhost:1/mcp");
                assert_eq!(
                    headers,
                    vec![("Authorization".to_string(), "Bearer t".to_string())]
                );
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
}
