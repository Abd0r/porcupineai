//! `invoke_tool`: executes any registered deferred tool (MCP connectors,
//! specialized built-ins like `browser_*`, `lsp_*`, etc.) by exact name.
//!
//! Keeping deferred tools out of `CompletionRequest.tools[]` and invoking them
//! through this single static gateway keeps the provider KV prompt-cache prefix
//! 100% byte-frozen while cutting baseline tool-schema overhead by ~80-90%.

use crate::util::{object_schema, req_str};
use async_trait::async_trait;
use porcupine_core::{
    PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolRisk, ToolTrait,
};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

/// Shared map handle backing [`InvokeTool`], kept in sync by `ToolRegistry`.
pub type SharedToolMap = Arc<RwLock<BTreeMap<String, Arc<dyn ToolTrait>>>>;

#[derive(Clone)]
pub struct InvokeTool {
    tools: SharedToolMap,
}

impl std::fmt::Debug for InvokeTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InvokeTool").finish()
    }
}

impl InvokeTool {
    pub fn new(tools: SharedToolMap) -> Self {
        Self { tools }
    }
}

#[async_trait]
impl ToolTrait for InvokeTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "invoke_tool".to_string(),
            description: "Execute a deferred built-in or MCP tool by its exact name. \
                          Call `capability_search` first to discover tool names and their \
                          parameter schemas, then pass `name` and `arguments` here."
                .to_string(),
            parameters: object_schema(
                json!({
                    "name": {
                        "type": "string",
                        "description": "Exact name of the deferred tool (e.g. `mcp_gmail_list_messages` or `lsp_diagnostics`)"
                    },
                    "arguments": {
                        "type": "object",
                        "description": "JSON object of arguments matching the target tool's schema"
                    }
                }),
                &["name"],
            ),
            // Conservative outer risk; the target tool enforces its own PolicyEngine checks.
            risk: ToolRisk::Mutating,
            category: "meta".to_string(),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutput> {
        let name = req_str(&args, "invoke_tool", "name")?;
        if name == "invoke_tool" {
            return Ok(ToolOutput::error(
                "invoke_tool: recursive invocation of `invoke_tool` is not allowed",
            ));
        }
        let target = {
            let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&name).cloned()
        };
        let Some(tool) = target else {
            return Err(PorcupineError::ToolNotFound(name));
        };
        let target_args = match args.get("arguments") {
            None | Some(Value::Null) => json!({}),
            Some(v) if v.is_object() => v.clone(),
            Some(_) => {
                return Err(PorcupineError::tool_args(
                    "invoke_tool",
                    "`arguments` must be a JSON object",
                ));
            }
        };
        tool.execute(target_args, ctx).await
    }
}
