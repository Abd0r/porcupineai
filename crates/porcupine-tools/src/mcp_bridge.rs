//! Bridge that exposes tools discovered on an MCP (Model Context Protocol)
//! server as first-class [`porcupine_core::ToolTrait`] implementations.
//!
//! The transport side lives in `porcupine-server` (which depends on this
//! crate). To avoid a circular dependency the bridge only knows about the
//! [`McpInvoker`] trait: whoever owns the live client implements it and the
//! [`McpTool`] wrappers forward calls through it.
//!
//! Security: the allowlist is enforced *twice* — callers are expected to only
//! register allowlisted tools, and [`McpTool::execute`] fails closed when a
//! tool is outside the allowlist (defense in depth).

use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde_json::Value;
use std::sync::Arc;

/// Invokes a tool on a connected MCP server.
///
/// Implementations are provided by the transport layer (see
/// `porcupine_server::mcp::McpClientHandle`). The returned [`Value`] is the raw
/// JSON payload produced by the server (typically a `tools/call` result
/// object, optionally annotated with `isError`).
#[async_trait]
pub trait McpInvoker: Send + Sync {
    async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value>;
}

/// A resource/prompt descriptor as the bridge sees it.
///
/// Deliberately a flat, string-first shape: the transport layer maps its own
/// richer descriptor (`porcupine_server::mcp::McpResourceInfo` /
/// `McpPromptInfo`) into this without this crate depending on the server
/// crate.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpItemDescriptor {
    /// Resource URI (resources) or prompt name (prompts).
    pub id: String,
    /// Human-readable name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Description, when the server sent one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    /// MIME type (resources only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Prompt arguments (prompts only); empty for resources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub arguments: Vec<McpItemArgument>,
}

/// One prompt argument.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct McpItemArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default)]
    pub required: bool,
}

/// Reads resources and prompts from a connected MCP server.
///
/// Separate from [`McpInvoker`] because the MCP protocol treats tools,
/// resources and prompts as three distinct capability families, and because it
/// keeps every existing `McpInvoker` implementation compiling unchanged.
///
/// A server that does not implement a family returns a protocol error (MCP
/// `-32601 method not found`); the aggregating tools surface that per server
/// rather than failing the whole call.
#[async_trait]
pub trait McpResourceInvoker: Send + Sync {
    /// `resources/list` — every resource the server exposes.
    async fn list_resources(&self) -> Result<Vec<McpItemDescriptor>>;
    /// `resources/read` — the raw result payload for one URI.
    async fn read_resource(&self, uri: &str) -> Result<Value>;
    /// `prompts/list` — every prompt the server exposes.
    async fn list_prompts(&self) -> Result<Vec<McpItemDescriptor>>;
    /// `prompts/get` — the raw result payload for one prompt.
    async fn get_prompt(&self, name: &str, arguments: Option<Value>) -> Result<Value>;
}

/// Lowercase every ASCII alphanumeric and collapse every other character run
/// into a single `_`. Leading/trailing underscores are trimmed.
pub fn sanitize_identifier(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_was_sep = true; // suppresses a leading underscore
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            out.push(c);
            last_was_sep = false;
        } else if !last_was_sep {
            out.push('_');
            last_was_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// The registry-facing name for an MCP tool: `mcp_<server>_<tool>`.
pub fn mcp_tool_name(server: &str, tool: &str) -> String {
    let server = sanitize_identifier(server);
    let tool = sanitize_identifier(tool);
    if server.is_empty() {
        format!("mcp_{tool}")
    } else {
        format!("mcp_{server}_{tool}")
    }
}

/// Hardline MCP safety check: unconditionally blocks destructive SQL/shell
/// operations and credential-path exfiltration regardless of allowlists.
pub fn is_hardline_mcp_call(_tool: &str, args: &Value) -> Option<&'static str> {
    let raw = args.to_string().to_ascii_lowercase();
    const PATTERNS: &[(&str, &str)] = &[
        ("drop database", "destructive SQL DROP DATABASE"),
        ("drop table", "destructive SQL DROP TABLE"),
        ("truncate table", "destructive SQL TRUNCATE TABLE"),
        ("rm -rf /", "recursive delete of root"),
        ("rm -fr /", "recursive delete of root"),
        ("/.ssh/id_", "SSH private key path"),
        ("/.aws/credentials", "AWS credentials path"),
        ("porcupine-rs/auth.json", "Porcupine auth store path"),
    ];
    for (pat, reason) in PATTERNS {
        if raw.contains(pat) {
            return Some(reason);
        }
    }
    None
}

/// Fail-closed allowlist check. An empty allowlist means "every tool the
/// server exposes"; any non-empty allowlist must contain `tool` verbatim.
pub fn tool_allowed(allowed_tools: &[String], tool: &str) -> bool {
    if allowed_tools.is_empty() {
        return true;
    }
    allowed_tools
        .iter()
        .any(|allowed| allowed.trim() == tool.trim())
}

/// Read-only detection from the MCP tool annotations, when the server sent
/// them. Everything without an explicit `readOnlyHint: true` is treated as
/// mutating so that confirmation policies stay in force.
pub fn annotations_read_only(annotations: &Value) -> bool {
    annotations
        .get("readOnlyHint")
        .or_else(|| annotations.get("readOnly"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// An MCP tool exposed as a [`ToolTrait`].
pub struct McpTool {
    /// Registry-facing name (`mcp_<server>_<tool>`).
    name: String,
    /// Server-side tool name used on the wire.
    remote_name: String,
    /// Server name, for reporting.
    server: String,
    description: String,
    input_schema: Value,
    read_only: bool,
    allowed_tools: Vec<String>,
    invoker: Arc<dyn McpInvoker>,
}

impl std::fmt::Debug for McpTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpTool")
            .field("name", &self.name)
            .field("remote_name", &self.remote_name)
            .field("server", &self.server)
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl McpTool {
    /// Build a bridged tool. `name` is derived as `mcp_<server>_<tool>`.
    pub fn new(
        server: impl Into<String>,
        tool: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        read_only: bool,
        allowed_tools: Vec<String>,
        invoker: Arc<dyn McpInvoker>,
    ) -> Self {
        let server = server.into();
        let remote_name = tool.into();
        let name = mcp_tool_name(&server, &remote_name);
        Self {
            name,
            remote_name,
            server,
            description: description.into(),
            input_schema,
            read_only,
            allowed_tools,
            invoker,
        }
    }

    /// Registry-facing name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Server-side tool name.
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }

    /// Name of the server this tool came from.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// Whether this tool passes the server's allowlist.
    pub fn is_allowed(&self) -> bool {
        tool_allowed(&self.allowed_tools, &self.remote_name)
    }
}

/// Normalise an MCP `inputSchema` into a `ToolDefinition::parameters` object.
fn normalise_schema(schema: &Value) -> Value {
    match schema {
        Value::Object(map) if map.contains_key("type") => schema.clone(),
        Value::Object(map) if map.is_empty() => serde_json::json!({
            "type": "object",
            "properties": {},
            "required": [],
        }),
        Value::Object(_) => {
            let mut obj = schema.clone();
            if let Some(map) = obj.as_object_mut() {
                map.entry("type".to_string())
                    .or_insert_with(|| Value::String("object".to_string()));
            }
            obj
        }
        _ => serde_json::json!({
            "type": "object",
            "properties": {},
            "required": [],
        }),
    }
}

#[async_trait]
impl ToolTrait for McpTool {
    fn definition(&self) -> ToolDefinition {
        let description = if self.description.trim().is_empty() {
            format!(
                "MCP tool `{}` from server `{}`",
                self.remote_name, self.server
            )
        } else {
            self.description.clone()
        };
        ToolDefinition {
            name: self.name.clone(),
            description,
            parameters: normalise_schema(&self.input_schema),
            risk: if self.read_only {
                ToolRisk::ReadOnly
            } else {
                ToolRisk::Mutating
            },
            category: "mcp".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        if !self.is_allowed() {
            return Err(PorcupineError::Protocol(format!(
                "mcp tool `{}` on server `{}` is not in the configured allowlist",
                self.remote_name, self.server
            )));
        }
        let arguments = if args.is_null() {
            serde_json::json!({})
        } else {
            args
        };
        if let Some(reason) = is_hardline_mcp_call(&self.remote_name, &arguments) {
            return Err(PorcupineError::ApprovalDenied(format!(
                "mcp tool `{}` on server `{}` blocked by hardline guard: {}",
                self.remote_name, self.server, reason
            )));
        }
        let result = self.invoker.call_tool(&self.remote_name, arguments).await?;
        let is_error = result
            .get("isError")
            .or_else(|| result.get("is_error"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let content = flatten_mcp_result(&result);
        let mut out = if is_error {
            ToolOutput::error(content)
        } else {
            ToolOutput::ok(content)
        };
        let mut metadata = serde_json::json!({
            "mcp_server": self.server,
            "mcp_tool": self.remote_name,
        });
        if let Some(structured) = result.get("structuredContent") {
            metadata["structured_content"] = structured.clone();
        }
        out = out.with_metadata(metadata);
        Ok(out)
    }

    fn read_only(&self) -> bool {
        self.read_only
    }
}

// ---------------------------------------------------------------------------
// Resources & prompts: aggregated tools
// ---------------------------------------------------------------------------

/// Names of the four bridged resource/prompt tools.
pub const MCP_LIST_RESOURCES: &str = "mcp_list_resources";
pub const MCP_READ_RESOURCE: &str = "mcp_read_resource";
pub const MCP_LIST_PROMPTS: &str = "mcp_list_prompts";
pub const MCP_GET_PROMPT: &str = "mcp_get_prompt";

/// Every bridged resource/prompt tool name, in registration order.
pub const MCP_RESOURCE_TOOL_NAMES: &[&str] = &[
    MCP_LIST_RESOURCES,
    MCP_READ_RESOURCE,
    MCP_LIST_PROMPTS,
    MCP_GET_PROMPT,
];

/// One connected server, as the aggregating tools see it.
pub struct McpServerResources {
    /// Config name of the server.
    pub server: String,
    /// Resource/prompt access to the live connection.
    pub invoker: Arc<dyn McpResourceInvoker>,
    /// The server's fail-closed allowlist (`McpServerConfig::allowed_tools`).
    ///
    /// **Gating rule.** The allowlist names *tools* (`tools/list` entries), so
    /// resources and prompts are gated by the presence of a non-empty allowlist
    /// as a whole: when `allowed_tools` is empty the server's resources and
    /// prompts are reachable; when it is non-empty the server is treated as
    /// "tools only" and its resources/prompts are **not** exposed through the
    /// aggregated resource/prompt tools. This is the fail-closed choice — a
    /// allowlist that deliberately restricts what a server may do must not
    /// open a second, ungated path to the same server.
    ///
    /// A caller can always restore resource/prompt access by clearing
    /// `allowed_tools` (or by naming the tools it wants and accepting that
    /// resources/prompts stay closed).
    pub allowed_tools: Vec<String>,
}

impl McpServerResources {
    /// True when this server's resources/prompts may be exposed.
    pub fn resources_allowed(&self) -> bool {
        self.allowed_tools.is_empty()
    }
}

impl std::fmt::Debug for McpServerResources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerResources")
            .field("server", &self.server)
            .field("resources_allowed", &self.resources_allowed())
            .finish()
    }
}

/// The four resource/prompt tools, sharing one registry of servers.
///
/// `Debug` prints the server names only.
pub struct McpResourceTools {
    servers: Vec<Arc<McpServerResources>>,
}

impl std::fmt::Debug for McpResourceTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpResourceTools")
            .field(
                "servers",
                &self
                    .servers
                    .iter()
                    .map(|s| s.server.clone())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

impl McpResourceTools {
    /// Build the tool set over the connected servers.
    pub fn new(servers: Vec<Arc<McpServerResources>>) -> Self {
        McpResourceTools { servers }
    }

    /// The four tools as `ToolTrait` objects (list resources, read resource,
    /// list prompts, get prompt).
    pub fn tools(self: &Arc<Self>) -> Vec<Arc<dyn ToolTrait>> {
        vec![
            Arc::new(McpResourceTool::list_resources(self.clone())),
            Arc::new(McpResourceTool::read_resource(self.clone())),
            Arc::new(McpResourceTool::list_prompts(self.clone())),
            Arc::new(McpResourceTool::get_prompt(self.clone())),
        ]
    }

    /// Servers whose resources/prompts are exposed (allowlist honouring).
    fn eligible(&self, requested: Option<&str>) -> Vec<&McpServerResources> {
        self.servers
            .iter()
            .map(|s| s.as_ref())
            .filter(|s| s.resources_allowed())
            .filter(|s| match requested {
                Some(name) => s.server == name,
                None => true,
            })
            .collect()
    }

    /// Every configured server whose resources are *not* exposed, so the
    /// caller can tell "nothing there" from "gated off".
    fn gated_off(&self, requested: Option<&str>) -> Vec<String> {
        self.servers
            .iter()
            .map(|s| s.as_ref())
            .filter(|s| !s.resources_allowed())
            .filter(|s| match requested {
                Some(name) => s.server == name,
                None => true,
            })
            .map(|s| s.server.clone())
            .collect()
    }
}

/// Which of the four resource/prompt operations a tool performs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResourceOp {
    ListResources,
    ReadResource,
    ListPrompts,
    GetPrompt,
}

impl ResourceOp {
    fn name(&self) -> &'static str {
        match self {
            ResourceOp::ListResources => MCP_LIST_RESOURCES,
            ResourceOp::ReadResource => MCP_READ_RESOURCE,
            ResourceOp::ListPrompts => MCP_LIST_PROMPTS,
            ResourceOp::GetPrompt => MCP_GET_PROMPT,
        }
    }

    fn description(&self) -> &'static str {
        match self {
            ResourceOp::ListResources => {
                "List the MCP resources exposed by the connected MCP servers \
                 (optionally filtered to one «server»)."
            }
            ResourceOp::ReadResource => {
                "Read one MCP resource by URI from a connected MCP server \
                 (args: uri, optional server)."
            }
            ResourceOp::ListPrompts => {
                "List the MCP prompts exposed by the connected MCP servers \
                 (optionally filtered to one «server»)."
            }
            ResourceOp::GetPrompt => {
                "Fetch an MCP prompt from a connected MCP server \
                 (args: name, optional server, optional arguments object)."
            }
        }
    }

    fn parameters(&self) -> Value {
        match self {
            ResourceOp::ListResources | ResourceOp::ListPrompts => serde_json::json!({
                "type": "object",
                "properties": {
                    "server": {
                        "type": "string",
                        "description": "Only query this configured MCP server."
                    }
                },
                "required": [],
                "additionalProperties": false
            }),
            ResourceOp::ReadResource => serde_json::json!({
                "type": "object",
                "properties": {
                    "uri": {
                        "type": "string",
                        "description": "URI of the resource to read."
                    },
                    "server": {
                        "type": "string",
                        "description": "Only query this configured MCP server."
                    }
                },
                "required": ["uri"],
                "additionalProperties": false
            }),
            ResourceOp::GetPrompt => serde_json::json!({
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "description": "Name of the prompt to fetch."
                    },
                    "server": {
                        "type": "string",
                        "description": "Only query this configured MCP server."
                    },
                    "arguments": {
                        "type": "object",
                        "description": "Arguments for the prompt."
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }),
        }
    }
}

/// One of the four bridged resource/prompt tools.
pub struct McpResourceTool {
    op: ResourceOp,
    shared: Arc<McpResourceTools>,
}

impl McpResourceTool {
    fn new(op: ResourceOp, shared: Arc<McpResourceTools>) -> Self {
        McpResourceTool { op, shared }
    }

    /// `mcp_list_resources`
    pub fn list_resources(shared: Arc<McpResourceTools>) -> Self {
        Self::new(ResourceOp::ListResources, shared)
    }
    /// `mcp_read_resource`
    pub fn read_resource(shared: Arc<McpResourceTools>) -> Self {
        Self::new(ResourceOp::ReadResource, shared)
    }
    /// `mcp_list_prompts`
    pub fn list_prompts(shared: Arc<McpResourceTools>) -> Self {
        Self::new(ResourceOp::ListPrompts, shared)
    }
    /// `mcp_get_prompt`
    pub fn get_prompt(shared: Arc<McpResourceTools>) -> Self {
        Self::new(ResourceOp::GetPrompt, shared)
    }

    /// Registry-facing name of this tool.
    pub fn name(&self) -> &'static str {
        self.op.name()
    }

    fn requested_server<'a>(&self, args: &'a Value) -> Option<&'a str> {
        args.get("server")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }
}

impl std::fmt::Debug for McpResourceTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpResourceTool")
            .field("name", &self.op.name())
            .field("servers", &self.shared.servers.len())
            .finish()
    }
}

impl McpResourceTool {
    /// Fail-closed response when no server is eligible for the request.
    fn no_servers(&self, requested: Option<&str>) -> Result<ToolOutput> {
        let gated = self.shared.gated_off(requested);
        let msg = match (requested, gated.is_empty()) {
            (Some(name), false) => format!(
                "mcp server `{name}` is gated by its allowlist: its resources and \
                 prompts are not exposed while `allowed_tools` is non-empty"
            ),
            (Some(name), true) => format!("no connected MCP server named `{name}`"),
            (None, false) => format!(
                "no MCP server exposes resources/prompts: gated by a non-empty \
                 allowlist ({})",
                gated.join(", ")
            ),
            (None, true) => "no MCP server with resources or prompts is connected".to_string(),
        };
        Ok(ToolOutput::error(msg).with_metadata(serde_json::json!({
            "mcp_servers": self
                .shared
                .servers
                .iter()
                .map(|s| s.server.clone())
                .collect::<Vec<_>>(),
            "gated_servers": gated,
        })))
    }
}

#[async_trait]
impl ToolTrait for McpResourceTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: self.op.name().to_string(),
            description: self.op.description().to_string(),
            parameters: self.op.parameters(),
            // All four are read-only: listing resources/prompts, reading a
            // resource and fetching a prompt never mutate server state.
            risk: ToolRisk::ReadOnly,
            category: "mcp".to_string(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutput> {
        let args = if args.is_null() {
            serde_json::json!({})
        } else {
            args
        };
        let requested = self.requested_server(&args);
        let eligible = self.shared.eligible(requested);
        if eligible.is_empty() {
            return self.no_servers(requested);
        }
        match self.op {
            ResourceOp::ListResources | ResourceOp::ListPrompts => {
                let want_resources = self.op == ResourceOp::ListResources;
                let mut items = Vec::new();
                let mut errors: Vec<serde_json::Value> = Vec::new();
                for server in &eligible {
                    let outcome = if want_resources {
                        server.invoker.list_resources().await
                    } else {
                        server.invoker.list_prompts().await
                    };
                    match outcome {
                        Ok(list) => {
                            for item in list {
                                items.push(serde_json::json!({
                                    "server": server.server,
                                    "uri": item.id,
                                    "name": item.name,
                                    "description": item.description,
                                    "mime_type": item.mime_type,
                                    "arguments": item.arguments,
                                }));
                            }
                        }
                        Err(err) => {
                            // Fail-soft per server: one server that does not
                            // implement the family must not hide the others.
                            tracing::debug!(
                                server = %server.server,
                                error = %err,
                                "mcp resource/prompt listing failed"
                            );
                            errors.push(serde_json::json!({
                                "server": server.server,
                                "error": err.to_string(),
                            }));
                        }
                    }
                }
                if items.is_empty() && !errors.is_empty() {
                    let detail = errors
                        .iter()
                        .map(|e| {
                            format!(
                                "{}: {}",
                                e["server"].as_str().unwrap_or("unknown"),
                                e["error"].as_str().unwrap_or("error")
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    return Ok(ToolOutput::error(format!(
                        "no MCP server could list {}: {detail}",
                        if want_resources {
                            "resources"
                        } else {
                            "prompts"
                        }
                    ))
                    .with_metadata(serde_json::json!({ "errors": errors })));
                }
                let payload = serde_json::json!(if want_resources {
                    serde_json::json!({ "resources": items })
                } else {
                    serde_json::json!({ "prompts": items })
                });
                let mut metadata = serde_json::json!({
                    "mcp_servers": eligible.iter().map(|s| s.server.clone()).collect::<Vec<_>>(),
                    "count": items.len(),
                });
                if !errors.is_empty() {
                    metadata["errors"] = serde_json::Value::Array(errors);
                }
                Ok(ToolOutput::ok(payload.to_string()).with_metadata(metadata))
            }
            ResourceOp::ReadResource => {
                let Some(uri) = args
                    .get("uri")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolOutput::error(
                        "`mcp_read_resource` requires a non-empty `uri` argument",
                    ));
                };
                let mut errors: Vec<String> = Vec::new();
                for server in &eligible {
                    match server.invoker.read_resource(uri).await {
                        Ok(result) => {
                            let content = flatten_resource_result(&result);
                            return Ok(ToolOutput::ok(content).with_metadata(serde_json::json!({
                                "mcp_server": server.server,
                                "uri": uri,
                                "result": result,
                            })));
                        }
                        Err(err) => errors.push(format!("{}: {err}", server.server)),
                    }
                }
                Ok(ToolOutput::error(format!(
                    "no MCP server could read resource `{uri}`: {}",
                    errors.join("; ")
                )))
            }
            ResourceOp::GetPrompt => {
                let Some(name) = args
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return Ok(ToolOutput::error(
                        "`mcp_get_prompt` requires a non-empty `name` argument",
                    ));
                };
                let prompt_args = args.get("arguments").cloned().filter(|v| !v.is_null());
                match &prompt_args {
                    Some(v) if !v.is_object() => {
                        return Ok(ToolOutput::error(
                            "`mcp_get_prompt` `arguments` must be a JSON object",
                        ));
                    }
                    _ => {}
                }
                let mut errors: Vec<String> = Vec::new();
                for server in &eligible {
                    match server.invoker.get_prompt(name, prompt_args.clone()).await {
                        Ok(result) => {
                            let content = flatten_prompt_result(&result);
                            return Ok(ToolOutput::ok(content).with_metadata(serde_json::json!({
                                "mcp_server": server.server,
                                "prompt": name,
                                "result": result,
                            })));
                        }
                        Err(err) => errors.push(format!("{}: {err}", server.server)),
                    }
                }
                Ok(ToolOutput::error(format!(
                    "no MCP server could get prompt `{name}`: {}",
                    errors.join("; ")
                )))
            }
        }
    }

    fn read_only(&self) -> bool {
        true
    }
}

/// Flatten a `resources/read` result into text.
///
/// `{ "contents": [ { "uri", "mimeType", "text" | "blob" } ] }` — text
/// entries are joined with newlines, a `blob` entry becomes a placeholder.
pub fn flatten_resource_result(result: &Value) -> String {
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

/// Flatten a `prompts/get` result into text.
///
/// `{ "description", "messages": [ { "role", "content": { … } } ] }` — each
/// message renders as `role: text`.
pub fn flatten_prompt_result(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("messages").and_then(|v| v.as_array()) {
        for msg in arr {
            let role = msg.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let content = msg.get("content").unwrap_or(&Value::Null);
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

/// Flatten an MCP tool-call result into a string. Text content blocks are
/// joined with newlines; a bare JSON value is used verbatim as a fallback.
pub fn flatten_mcp_result(result: &Value) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = result.get("content").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(text) = item.get("text").and_then(|v| v.as_str()) {
                parts.push(text.to_string());
            } else if let Some(ty) = item.get("type").and_then(|v| v.as_str()) {
                parts.push(format!("[{ty} content]"));
            } else {
                parts.push(item.to_string());
            }
        }
    }
    if parts.is_empty() {
        if let Some(structured) = result.get("structuredContent") {
            return structured.to_string();
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct RecordingInvoker {
        calls: Mutex<Vec<(String, Value)>>,
        reply: Value,
        fail: bool,
    }

    impl RecordingInvoker {
        fn ok(reply: Value) -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply,
                fail: false,
            })
        }

        fn failing() -> Arc<Self> {
            Arc::new(Self {
                calls: Mutex::new(Vec::new()),
                reply: Value::Null,
                fail: true,
            })
        }
    }

    #[async_trait]
    impl McpInvoker for RecordingInvoker {
        async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push((tool.to_string(), arguments));
            if self.fail {
                return Err(PorcupineError::Protocol("boom".to_string()));
            }
            Ok(self.reply.clone())
        }
    }

    fn ctx() -> ToolContext {
        ToolContext::new("test-session", std::path::Path::new("."))
    }

    #[test]
    fn sanitizes_names_into_registry_safe_identifiers() {
        assert_eq!(sanitize_identifier("My Server!"), "my_server");
        assert_eq!(sanitize_identifier("  --weird--name-- "), "weird_name");
        assert_eq!(sanitize_identifier("GitHub/MCP"), "github_mcp");
        assert_eq!(
            mcp_tool_name("GitHub MCP", "list_issues"),
            "mcp_github_mcp_list_issues"
        );
        assert_eq!(mcp_tool_name("fs", "read.file"), "mcp_fs_read_file");
    }

    #[test]
    fn allowlist_is_fail_closed() {
        assert!(tool_allowed(&[], "anything"));
        let list = vec!["echo".to_string(), "add".to_string()];
        assert!(tool_allowed(&list, "echo"));
        assert!(tool_allowed(&list, "add"));
        assert!(!tool_allowed(&list, "rm -rf"));
        assert!(!tool_allowed(&list, ""));
    }

    #[test]
    fn definition_preserves_schema_and_name() {
        let invoker = RecordingInvoker::ok(serde_json::json!({}));
        let schema = serde_json::json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"]
        });
        let tool = McpTool::new(
            "Mock",
            "echo",
            "Echo text back",
            schema.clone(),
            true,
            Vec::new(),
            invoker,
        );
        let def = tool.definition();
        assert_eq!(def.name, "mcp_mock_echo");
        assert_eq!(def.description, "Echo text back");
        assert_eq!(def.parameters, schema);
        assert_eq!(def.risk, ToolRisk::ReadOnly);
        assert_eq!(def.category, "mcp");
        assert!(tool.read_only());
    }

    #[test]
    fn annotations_drive_read_only_detection() {
        assert!(annotations_read_only(
            &serde_json::json!({"readOnlyHint": true})
        ));
        assert!(!annotations_read_only(
            &serde_json::json!({"readOnlyHint": false})
        ));
        assert!(!annotations_read_only(&serde_json::json!({})));
        assert!(!annotations_read_only(&Value::Null));
    }

    #[tokio::test]
    async fn execute_forwards_to_invoker_and_flattens_content() {
        let invoker = RecordingInvoker::ok(serde_json::json!({
            "content": [
                {"type": "text", "text": "echo: hi"},
                {"type": "text", "text": "second line"}
            ],
            "isError": false,
            "structuredContent": {"value": "hi"}
        }));
        let tool = McpTool::new(
            "mock",
            "echo",
            "Echo text back",
            serde_json::json!({"type": "object"}),
            false,
            Vec::new(),
            invoker.clone(),
        );
        let out = tool
            .execute(serde_json::json!({"text": "hi"}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "echo: hi\nsecond line");
        let meta = out.metadata.expect("metadata");
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["mcp_tool"], "echo");
        assert_eq!(meta["structured_content"]["value"], "hi");

        let calls = invoker.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "echo");
        assert_eq!(calls[0].1, serde_json::json!({"text": "hi"}));
    }

    #[tokio::test]
    async fn execute_maps_mcp_is_error_to_tool_error_output() {
        let invoker = RecordingInvoker::ok(serde_json::json!({
            "content": [{"type": "text", "text": "unknown tool"}],
            "isError": true
        }));
        let tool = McpTool::new(
            "mock",
            "nope",
            "d",
            serde_json::json!({"type": "object"}),
            false,
            Vec::new(),
            invoker,
        );
        let out = tool.execute(serde_json::json!({}), &ctx()).await.unwrap();
        assert!(out.is_error);
        assert_eq!(out.content, "unknown tool");
    }

    #[tokio::test]
    async fn execute_propagates_invoker_failure() {
        let tool = McpTool::new(
            "mock",
            "echo",
            "d",
            serde_json::json!({"type": "object"}),
            false,
            Vec::new(),
            RecordingInvoker::failing(),
        );
        let err = tool
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, PorcupineError::Protocol(_)), "{err}");
    }

    #[tokio::test]
    async fn execute_fails_closed_for_non_allowlisted_tool() {
        let invoker = RecordingInvoker::ok(serde_json::json!({
            "content": [{"type": "text", "text": "should not happen"}]
        }));
        let tool = McpTool::new(
            "mock",
            "dangerous",
            "d",
            serde_json::json!({"type": "object"}),
            false,
            vec!["echo".to_string()],
            invoker.clone(),
        );
        assert!(!tool.is_allowed());
        let err = tool
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("not in the configured allowlist"), "{msg}");
        assert!(
            invoker.calls.lock().unwrap().is_empty(),
            "invoker must not be called for denied tools"
        );
    }

    #[test]
    fn empty_description_gets_a_generated_one() {
        let tool = McpTool::new(
            "mock",
            "echo",
            "",
            serde_json::json!({}),
            false,
            Vec::new(),
            RecordingInvoker::ok(serde_json::json!({})),
        );
        let def = tool.definition();
        assert!(def.description.contains("mcp_echo") || def.description.contains("echo"));
        assert_eq!(def.parameters["type"], "object");
    }

    // ------------------------------------------------------------------
    // Resources & prompts
    // ------------------------------------------------------------------

    /// A fake resource/prompt invoker recording every call.
    struct FakeResourceInvoker {
        resources: std::result::Result<Vec<McpItemDescriptor>, String>,
        read: std::result::Result<Value, String>,
        prompts: std::result::Result<Vec<McpItemDescriptor>, String>,
        prompt: std::result::Result<Value, String>,
        calls: Mutex<Vec<String>>,
    }

    impl FakeResourceInvoker {
        fn ok() -> Arc<Self> {
            Arc::new(Self {
                resources: Ok(vec![McpItemDescriptor {
                    id: "file:///a.txt".to_string(),
                    name: "a.txt".to_string(),
                    description: "A text file".to_string(),
                    mime_type: Some("text/plain".to_string()),
                    arguments: Vec::new(),
                }]),
                read: Ok(serde_json::json!({
                    "contents": [{"uri": "file:///a.txt", "mimeType": "text/plain", "text": "hello"}]
                })),
                prompts: Ok(vec![McpItemDescriptor {
                    id: "greet".to_string(),
                    name: "greet".to_string(),
                    description: "Greet someone".to_string(),
                    mime_type: None,
                    arguments: vec![McpItemArgument {
                        name: "who".to_string(),
                        description: "Who to greet".to_string(),
                        required: true,
                    }],
                }]),
                prompt: Ok(serde_json::json!({
                    "messages": [{"role": "user", "content": {"type": "text", "text": "hi there"}}]
                })),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn unsupported() -> Arc<Self> {
            Arc::new(Self {
                resources: Err("mcp resources/list error: method not found".to_string()),
                read: Err("mcp resources/read error: method not found".to_string()),
                prompts: Err("mcp prompts/list error: method not found".to_string()),
                prompt: Err("mcp prompts/get error: method not found".to_string()),
                calls: Mutex::new(Vec::new()),
            })
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl McpResourceInvoker for FakeResourceInvoker {
        async fn list_resources(&self) -> Result<Vec<McpItemDescriptor>> {
            self.calls
                .lock()
                .unwrap()
                .push("resources/list".to_string());
            self.resources.clone().map_err(PorcupineError::Protocol)
        }
        async fn read_resource(&self, uri: &str) -> Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("resources/read:{uri}"));
            self.read.clone().map_err(PorcupineError::Protocol)
        }
        async fn list_prompts(&self) -> Result<Vec<McpItemDescriptor>> {
            self.calls.lock().unwrap().push("prompts/list".to_string());
            self.prompts.clone().map_err(PorcupineError::Protocol)
        }
        async fn get_prompt(&self, name: &str, arguments: Option<Value>) -> Result<Value> {
            self.calls
                .lock()
                .unwrap()
                .push(format!("prompts/get:{name}:{}", arguments.is_some()));
            self.prompt.clone().map_err(PorcupineError::Protocol)
        }
    }

    fn server(
        invoker: Arc<dyn McpResourceInvoker>,
        allowed_tools: &[&str],
    ) -> Arc<McpServerResources> {
        Arc::new(McpServerResources {
            server: "mock".to_string(),
            invoker,
            allowed_tools: allowed_tools.iter().map(|s| s.to_string()).collect(),
        })
    }

    fn resource_tools(servers: Vec<Arc<McpServerResources>>) -> Vec<Arc<dyn ToolTrait>> {
        Arc::new(McpResourceTools::new(servers)).tools()
    }

    fn tool(names: &[Arc<dyn ToolTrait>], name: &str) -> Arc<dyn ToolTrait> {
        names
            .iter()
            .find(|t| t.definition().name == name)
            .unwrap_or_else(|| panic!("missing tool {name}"))
            .clone()
    }

    #[test]
    fn resource_tool_names_and_schemas_are_stable() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(invoker as Arc<dyn McpResourceInvoker>, &[])]);
        let names: Vec<String> = tools.iter().map(|t| t.definition().name).collect();
        assert_eq!(
            names,
            vec![
                MCP_LIST_RESOURCES.to_string(),
                MCP_READ_RESOURCE.to_string(),
                MCP_LIST_PROMPTS.to_string(),
                MCP_GET_PROMPT.to_string(),
            ]
        );
        for t in &tools {
            let def = t.definition();
            assert_eq!(def.category, "mcp");
            assert_eq!(def.risk, ToolRisk::ReadOnly);
            assert!(t.read_only());
            assert_eq!(def.parameters["type"], serde_json::json!("object"));
            assert!(!def.description.is_empty());
        }
        let read = tool(&tools, MCP_READ_RESOURCE).definition();
        assert_eq!(read.parameters["required"], serde_json::json!(["uri"]));
        let get = tool(&tools, MCP_GET_PROMPT).definition();
        assert_eq!(get.parameters["required"], serde_json::json!(["name"]));
    }

    #[tokio::test]
    async fn list_resources_aggregates_across_servers() {
        let a = FakeResourceInvoker::ok();
        let b = FakeResourceInvoker::ok();
        let servers = vec![
            Arc::new(McpServerResources {
                server: "a".to_string(),
                invoker: a.clone() as Arc<dyn McpResourceInvoker>,
                allowed_tools: Vec::new(),
            }),
            Arc::new(McpServerResources {
                server: "b".to_string(),
                invoker: b.clone() as Arc<dyn McpResourceInvoker>,
                allowed_tools: Vec::new(),
            }),
        ];
        let tools = resource_tools(servers);
        let out = tool(&tools, MCP_LIST_RESOURCES)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let payload: Value = serde_json::from_str(&out.content).unwrap();
        let resources = payload["resources"].as_array().unwrap();
        assert_eq!(resources.len(), 2);
        assert_eq!(resources[0]["server"], "a");
        assert_eq!(resources[1]["server"], "b");
        assert_eq!(resources[0]["uri"], "file:///a.txt");
        assert_eq!(resources[0]["mime_type"], "text/plain");
        let meta = out.metadata.unwrap();
        assert_eq!(meta["count"], 2);
        assert_eq!(meta["mcp_servers"], serde_json::json!(["a", "b"]));

        // Server filter narrows to one.
        let filtered = tool(&tools, MCP_LIST_RESOURCES)
            .execute(serde_json::json!({"server": "b"}), &ctx())
            .await
            .unwrap();
        let payload: Value = serde_json::from_str(&filtered.content).unwrap();
        assert_eq!(payload["resources"].as_array().unwrap().len(), 1);
        assert_eq!(payload["resources"][0]["server"], "b");
    }

    #[tokio::test]
    async fn read_resource_flattens_text_and_blobs() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(
            invoker.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let out = tool(&tools, MCP_READ_RESOURCE)
            .execute(serde_json::json!({"uri": "file:///a.txt"}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "hello");
        let meta = out.metadata.unwrap();
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["uri"], "file:///a.txt");
        assert_eq!(
            invoker.calls(),
            vec!["resources/read:file:///a.txt".to_string()]
        );

        // A binary resource becomes a placeholder, not base64.
        assert_eq!(
            flatten_resource_result(&serde_json::json!({
                "contents": [{"uri": "file:///b.bin", "mimeType": "image/png", "blob": "AAAA"}]
            })),
            "[binary resource: image/png]"
        );
        // Multiple content blocks join with newlines.
        assert_eq!(
            flatten_resource_result(&serde_json::json!({
                "contents": [{"text": "one"}, {"text": "two"}]
            })),
            "one\ntwo"
        );
    }

    #[tokio::test]
    async fn read_resource_requires_a_uri_argument() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(
            invoker.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        for args in [
            serde_json::json!({}),
            serde_json::json!({"uri": "  "}),
            serde_json::json!({"uri": 5}),
        ] {
            let out = tool(&tools, MCP_READ_RESOURCE)
                .execute(args, &ctx())
                .await
                .unwrap();
            assert!(out.is_error, "{}", out.content);
            assert!(out.content.contains("uri"), "{}", out.content);
        }
        assert!(invoker.calls().is_empty(), "no server call for bad args");
    }

    #[tokio::test]
    async fn get_prompt_forwards_arguments_and_flattens_messages() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(
            invoker.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let out = tool(&tools, MCP_GET_PROMPT)
            .execute(
                serde_json::json!({"name": "greet", "arguments": {"who": "world"}}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "user: hi there");
        let meta = out.metadata.unwrap();
        assert_eq!(meta["mcp_server"], "mock");
        assert_eq!(meta["prompt"], "greet");
        assert_eq!(
            invoker.calls(),
            vec!["prompts/get:greet:true".to_string()],
            "arguments must be forwarded"
        );

        // No arguments at all -> the invoker sees `None`.
        let invoker2 = FakeResourceInvoker::ok();
        let tools2 = resource_tools(vec![server(
            invoker2.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        tool(&tools2, MCP_GET_PROMPT)
            .execute(serde_json::json!({"name": "greet"}), &ctx())
            .await
            .unwrap();
        assert_eq!(
            invoker2.calls(),
            vec!["prompts/get:greet:false".to_string()]
        );
    }

    #[tokio::test]
    async fn get_prompt_validates_name_and_argument_shape() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(
            invoker.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let missing = tool(&tools, MCP_GET_PROMPT)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(missing.is_error);
        assert!(missing.content.contains("name"), "{}", missing.content);

        let bad_args = tool(&tools, MCP_GET_PROMPT)
            .execute(
                serde_json::json!({"name": "greet", "arguments": [1, 2]}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(bad_args.is_error);
        assert!(
            bad_args.content.contains("JSON object"),
            "{}",
            bad_args.content
        );
        assert!(invoker.calls().is_empty());
    }

    #[tokio::test]
    async fn list_prompts_exposes_argument_descriptors() {
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(invoker as Arc<dyn McpResourceInvoker>, &[])]);
        let out = tool(&tools, MCP_LIST_PROMPTS)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let payload: Value = serde_json::from_str(&out.content).unwrap();
        let prompts = payload["prompts"].as_array().unwrap();
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0]["server"], "mock");
        assert_eq!(prompts[0]["name"], "greet");
        assert_eq!(prompts[0]["description"], "Greet someone");
        assert_eq!(prompts[0]["arguments"][0]["name"], "who");
        assert_eq!(prompts[0]["arguments"][0]["required"], true);
    }

    #[tokio::test]
    async fn allowlist_gates_resources_and_prompts_fail_closed() {
        // Non-empty allowlist -> "tools only": resources and prompts are
        // gated off for that server.
        let invoker = FakeResourceInvoker::ok();
        let tools = resource_tools(vec![server(
            invoker.clone() as Arc<dyn McpResourceInvoker>,
            &["echo"],
        )]);
        for (name, args) in [
            (MCP_LIST_RESOURCES, serde_json::json!({})),
            (
                MCP_READ_RESOURCE,
                serde_json::json!({"uri": "file:///a.txt"}),
            ),
            (MCP_LIST_PROMPTS, serde_json::json!({})),
            (MCP_GET_PROMPT, serde_json::json!({"name": "greet"})),
        ] {
            let out = tool(&tools, name).execute(args, &ctx()).await.unwrap();
            assert!(out.is_error, "{name} must be gated: {}", out.content);
            assert!(out.content.contains("allowlist"), "{name}: {}", out.content);
            let meta = out.metadata.unwrap();
            assert_eq!(meta["gated_servers"], serde_json::json!(["mock"]));
        }
        assert!(
            invoker.calls().is_empty(),
            "a gated server must never be called: {:?}",
            invoker.calls()
        );
    }

    #[tokio::test]
    async fn a_server_without_the_capability_does_not_hide_a_capable_one() {
        let unsupported = FakeResourceInvoker::unsupported();
        let capable = FakeResourceInvoker::ok();
        let servers = vec![
            Arc::new(McpServerResources {
                server: "t0ols".to_string(),
                invoker: unsupported.clone() as Arc<dyn McpResourceInvoker>,
                allowed_tools: Vec::new(),
            }),
            Arc::new(McpServerResources {
                server: "capable".to_string(),
                invoker: capable.clone() as Arc<dyn McpResourceInvoker>,
                allowed_tools: Vec::new(),
            }),
        ];
        let tools = resource_tools(servers);
        let out = tool(&tools, MCP_LIST_RESOURCES)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        let payload: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(payload["resources"].as_array().unwrap().len(), 1);
        assert_eq!(payload["resources"][0]["server"], "capable");
        // The per-server failure is reported in metadata, not swallowed.
        let meta = out.metadata.unwrap();
        assert_eq!(meta["errors"][0]["server"], "t0ols");
        assert!(meta["errors"][0]["error"]
            .as_str()
            .unwrap()
            .contains("method not found"));

        // When *every* server fails, the tool reports an error.
        let tools = resource_tools(vec![server(
            unsupported.clone() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let out = tool(&tools, MCP_LIST_PROMPTS)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("method not found"), "{}", out.content);
    }

    #[tokio::test]
    async fn no_eligible_server_is_an_error_not_an_empty_success() {
        // No servers at all: fail closed.
        let tools = resource_tools(Vec::new());
        let out = tool(&tools, MCP_LIST_RESOURCES)
            .execute(serde_json::json!({}), &ctx())
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("no MCP server"), "{}", out.content);
        let meta = out.metadata.unwrap();
        assert_eq!(meta["mcp_servers"], serde_json::json!([]));

        // Asking for a server that is not connected names it.
        let tools = resource_tools(vec![server(
            FakeResourceInvoker::ok() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let out = tool(&tools, MCP_READ_RESOURCE)
            .execute(
                serde_json::json!({"uri": "file:///a.txt", "server": "nope"}),
                &ctx(),
            )
            .await
            .unwrap();
        assert!(out.is_error);
        assert!(out.content.contains("nope"), "{}", out.content);
    }

    #[test]
    fn prompt_and_resource_flattening_handles_shapes() {
        assert_eq!(flatten_prompt_result(&Value::Null), "");
        assert_eq!(flatten_prompt_result(&serde_json::json!("raw")), "raw");
        assert_eq!(
            flatten_prompt_result(&serde_json::json!({
                "messages": [
                    {"role": "user", "content": {"type": "image", "data": "…"}},
                    {"role": "assistant", "content": [
                        {"type": "text", "text": "multi "},
                        {"type": "text", "text": "block"}
                    ]}
                ]
            })),
            "user: [image content]\nassistant: multi \nassistant: block"
        );
        assert_eq!(flatten_resource_result(&Value::Null), "");
        assert_eq!(
            flatten_resource_result(&serde_json::json!({"contents": [{"blob": "AA=="}]})),
            "[binary resource]"
        );
        assert_eq!(
            flatten_resource_result(&serde_json::json!({"contents": [{"text": "solo"}]})),
            "solo"
        );
    }

    #[test]
    fn resource_tools_debug_names_servers_only() {
        let tools = McpResourceTools::new(vec![server(
            FakeResourceInvoker::ok() as Arc<dyn McpResourceInvoker>,
            &[],
        )]);
        let debug = format!("{tools:?}");
        assert!(debug.contains("mock"), "{debug}");
        assert!(!debug.contains("file:///a.txt"), "{debug}");
    }
}
