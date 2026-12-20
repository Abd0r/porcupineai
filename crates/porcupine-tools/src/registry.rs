//! `ToolRegistry`: shared catalog of tools keyed by name.

use crate::background::{
    BackgroundTaskManager, BgKillTool, BgListTool, BgLogsTool, BgSendInputTool,
};
use crate::bash::BashTool;
use crate::capability::CapabilitySearchTool;
use crate::experiments::ExperimentsTool;
use crate::fs::{EditTool, ReadTool, WriteTool};
use crate::invoke_tool::{InvokeTool, SharedToolMap};
use crate::literature::LiteratureTool;
use crate::plan::PlanTool;
use crate::search::{FindTool, GrepTool};
use crate::webextract::WebExtractTool;
use crate::websearch::WebSearchTool;
use porcupine_core::{
    PlanRecord, PorcupineError, Result, ToolContext, ToolDefinition, ToolOutput, ToolTrait,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// Global registry of capability catalog handles so that a
/// `CapabilitySearchTool` registered through `register()` always shares its
/// catalog with the registry that owns it. Keyed by the capability tool's
/// description string (its definition name is always `capability_search`).
/// A shared catalog handle.
type CatalogHandle = Arc<RwLock<Vec<ToolDefinition>>>;

static CAPABILITY_HOOKS: std::sync::OnceLock<RwLock<BTreeMap<String, CatalogHandle>>> =
    std::sync::OnceLock::new();

fn capability_key(tool: &dyn ToolTrait) -> String {
    // The capability tool's definition is stable per instance; combine name
    // and category to stay collision-free for foreign implementations.
    let def = tool.definition();
    format!("{}::{}", def.name, def.category)
}

/// Register the catalog handle of a capability tool so `ToolRegistry`
/// refreshes it whenever tools are added.
pub fn register_capability_catalog(handle: CatalogHandle) -> String {
    let hooks = CAPABILITY_HOOKS.get_or_init(|| RwLock::new(BTreeMap::new()));
    let key = "capability_search::meta".to_string();
    if let Ok(mut guard) = hooks.write() {
        guard.insert(key.clone(), handle);
    }
    key
}

/// Registry of tools available to the agent, plus a shared catalog used by
/// `capability_search` and a handle to the live plan tool state.
pub struct ToolRegistry {
    tools: Arc<BTreeMap<String, Arc<dyn ToolTrait>>>,
    /// Names of tools whose schemas are deferred behind `capability_search` + `invoke_tool`.
    deferred: Arc<BTreeSet<String>>,
    /// Live shared map read by `InvokeTool` to dispatch deferred tools by exact name.
    shared_tools: SharedToolMap,
    catalog: Arc<RwLock<Vec<ToolDefinition>>>,
    plan_tool: Option<Arc<PlanTool>>,
    background: BackgroundTaskManager,
}

impl Clone for ToolRegistry {
    fn clone(&self) -> Self {
        let mut map = (*self.tools).clone();
        let shared_tools: SharedToolMap = Arc::new(RwLock::new(map.clone()));
        // Rebind `invoke_tool` to the cloned registry's own `shared_tools` so
        // mutations or scoping on the clone never alias the parent registry.
        if map.contains_key("invoke_tool") {
            map.insert(
                "invoke_tool".to_string(),
                Arc::new(InvokeTool::new(Arc::clone(&shared_tools))),
            );
            if let Ok(mut guard) = shared_tools.write() {
                *guard = map.clone();
            }
        }
        let defs = map.values().map(|t| t.definition()).collect();
        Self {
            tools: Arc::new(map),
            deferred: Arc::clone(&self.deferred),
            shared_tools,
            catalog: Arc::new(RwLock::new(defs)),
            plan_tool: self.plan_tool.clone(),
            background: self.background.clone(),
        }
    }
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRegistry")
            .field("tools", &self.tools.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::core()
    }
}

impl ToolRegistry {
    /// Empty registry.
    pub fn new() -> Self {
        Self {
            tools: Arc::new(BTreeMap::new()),
            deferred: Arc::new(BTreeSet::new()),
            shared_tools: Arc::new(RwLock::new(BTreeMap::new())),
            catalog: Arc::new(RwLock::new(Vec::new())),
            plan_tool: None,
            background: BackgroundTaskManager::new(),
        }
    }

    /// Registry with every core tool registered.
    pub fn core() -> Self {
        let plan_tool = Arc::new(PlanTool::new());
        let background = BackgroundTaskManager::new();
        let capability = CapabilitySearchTool::new_empty();
        let shared_catalog = capability.shared_catalog();

        let mut registry = Self {
            tools: Arc::new(BTreeMap::new()),
            deferred: Arc::new(BTreeSet::new()),
            shared_tools: Arc::new(RwLock::new(BTreeMap::new())),
            catalog: Arc::clone(&shared_catalog),
            plan_tool: Some(Arc::clone(&plan_tool)),
            background: background.clone(),
        };
        let tools: Vec<Arc<dyn ToolTrait>> = vec![
            Arc::new(ReadTool::new()),
            Arc::new(WriteTool::new()),
            Arc::new(EditTool::new()),
            Arc::new(GrepTool::new()),
            Arc::new(FindTool::new()),
            Arc::new(BashTool::with_background_manager(background.clone())),
            Arc::new(BgListTool::new(background.clone())),
            Arc::new(BgLogsTool::new(background.clone())),
            Arc::new(BgSendInputTool::new(background.clone())),
            Arc::new(BgKillTool::new(background)),
            Arc::new(WebSearchTool::new()),
            Arc::new(WebExtractTool::new()),
            Arc::new(LiteratureTool::new()),
            Arc::new(ExperimentsTool::new()),
            Arc::new(capability),
            Arc::clone(&plan_tool) as Arc<dyn ToolTrait>,
        ];
        for tool in tools {
            registry.register(tool);
        }
        registry
    }

    /// Access the shared background task manager for this registry.
    pub fn background_manager(&self) -> &BackgroundTaskManager {
        &self.background
    }

    /// Register (or replace) an eagerly exposed tool by its definition name.
    /// The shared catalog used by `capability_search` is refreshed automatically.
    pub fn register(&mut self, tool: Arc<dyn ToolTrait>) {
        let def = tool.definition();
        let name = def.name.clone();
        let tool = if name == "invoke_tool" {
            // Always bind `invoke_tool` to THIS registry's `shared_tools` so
            // scoped registries can never dispatch parent-only tools.
            Arc::new(InvokeTool::new(Arc::clone(&self.shared_tools))) as Arc<dyn ToolTrait>
        } else {
            tool
        };
        let mut map = (*self.tools).clone();
        map.insert(name.clone(), tool);
        if self.deferred.contains(&name) {
            let mut deferred = (*self.deferred).clone();
            deferred.remove(&name);
            self.deferred = Arc::new(deferred);
        }
        self.tools = Arc::new(map);
        self.sync_shared_tools();
        self.refresh_catalog();
    }

    /// Register a deferred tool: callable via `execute()` / `invoke_tool` and
    /// discoverable via `capability_search`, but omitted from `active_definitions()`
    /// so `CompletionRequest.tools[]` stays small and byte-frozen for prompt caching.
    pub fn register_deferred(&mut self, tool: Arc<dyn ToolTrait>) {
        let def = tool.definition();
        let name = def.name.clone();
        if name == "invoke_tool" || name == "capability_search" {
            self.register(tool);
            return;
        }
        let mut map = (*self.tools).clone();
        map.insert(name.clone(), tool);
        if !map.contains_key("invoke_tool") {
            map.insert(
                "invoke_tool".to_string(),
                Arc::new(InvokeTool::new(Arc::clone(&self.shared_tools))),
            );
        }
        let mut deferred = (*self.deferred).clone();
        deferred.insert(name);
        self.tools = Arc::new(map);
        self.deferred = Arc::new(deferred);
        self.sync_shared_tools();
        self.refresh_catalog();
    }

    /// Mark an already-registered tool as deferred (ensuring `invoke_tool` is active).
    pub fn defer_tool(&mut self, name: &str) {
        if !self.tools.contains_key(name) || name == "invoke_tool" || name == "capability_search" {
            return;
        }
        if !self.tools.contains_key("invoke_tool") {
            let mut map = (*self.tools).clone();
            map.insert(
                "invoke_tool".to_string(),
                Arc::new(InvokeTool::new(Arc::clone(&self.shared_tools))),
            );
            self.tools = Arc::new(map);
            self.sync_shared_tools();
        }
        let mut deferred = (*self.deferred).clone();
        deferred.insert(name.to_string());
        self.deferred = Arc::new(deferred);
        self.refresh_catalog();
    }

    /// Remove a tool by name (used when disabling `subagent` on depth-capped or
    /// read-only child runtimes, or pruning disconnected MCP tools on reload).
    pub fn remove(&mut self, name: &str) -> bool {
        if !self.tools.contains_key(name) {
            return false;
        }
        let mut map = (*self.tools).clone();
        map.remove(name);
        self.tools = Arc::new(map);
        if self.deferred.contains(name) {
            let mut deferred = (*self.deferred).clone();
            deferred.remove(name);
            self.deferred = Arc::new(deferred);
        }
        self.sync_shared_tools();
        self.refresh_catalog();
        true
    }

    fn sync_shared_tools(&self) {
        if let Ok(mut guard) = self.shared_tools.write() {
            *guard = (*self.tools).clone();
        }
    }

    /// Rebuild the shared catalog from the current definitions.
    ///
    /// `capability_search` holds a handle to the same `Arc<RwLock<..>>` that
    /// `core()`/`with_plan()` wired up. If a differently-sourced capability
    /// tool was registered, its own handle is refreshed via a registry-side
    /// hook so both views stay consistent.
    fn refresh_catalog(&mut self) {
        let defs = self.definitions();
        if let Ok(mut guard) = self.catalog.write() {
            *guard = defs.clone();
        }
        // If a foreign capability_search was registered, refresh its catalog.
        if let Some(tool) = self.tools.get("capability_search") {
            if let Some(hook) = CAPABILITY_HOOKS
                .get()
                .and_then(|hooks| hooks.read().ok())
                .and_then(|hooks| hooks.get(&capability_key(tool.as_ref())).cloned())
            {
                if let Ok(mut guard) = hook.write() {
                    *guard = defs;
                }
            }
        }
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolTrait>> {
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    /// Tool names sorted alphabetically.
    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    /// Definitions in registration-independent (alphabetical) order (all tools,
    /// including deferred ones).
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.values().map(|t| t.definition()).collect()
    }

    /// Eagerly exposed tool definitions only (alphabetical, byte-stable for KV caching).
    pub fn active_definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .filter(|(name, _)| !self.deferred.contains(*name))
            .map(|(_, t)| t.definition())
            .collect()
    }

    /// Deferred tool definitions only (alphabetical).
    pub fn deferred_definitions(&self) -> Vec<ToolDefinition> {
        self.tools
            .iter()
            .filter(|(name, _)| self.deferred.contains(*name))
            .map(|(_, t)| t.definition())
            .collect()
    }

    /// Number of deferred tools hidden behind `capability_search` + `invoke_tool`.
    pub fn deferred_count(&self) -> usize {
        self.deferred.len()
    }

    /// Compact, deterministic 1-line-per-group index of deferred tools for the
    /// frozen static system prompt (e.g. `- mcp_gmail (12 tools): ...`).
    pub fn deferred_summary(&self) -> String {
        if self.deferred.is_empty() {
            return String::new();
        }
        let mut groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for name in self.deferred.iter() {
            let group = deferred_group_key(name, self.tools.get(name).map(|t| t.definition().category));
            groups.entry(group).or_default().push(name.clone());
        }
        let mut out = String::new();
        for (group, names) in groups {
            let count = names.len();
            let preview: Vec<&str> = names.iter().take(6).map(|s| s.as_str()).collect();
            let ellipsis = if count > 6 {
                format!(", … (+{} more)", count - 6)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "- {} ({} {}): {}{}\n",
                group,
                count,
                if count == 1 { "tool" } else { "tools" },
                preview.join(", "),
                ellipsis
            ));
        }
        out
    }

    /// Execute a tool by name. Missing tools return `ToolNotFound`.
    pub async fn execute(
        &self,
        name: &str,
        args: serde_json::Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput> {
        let tool = self
            .get(name)
            .ok_or_else(|| PorcupineError::ToolNotFound(name.to_string()))?;
        tool.execute(args, ctx).await
    }

    /// Live plan snapshot from the registered plan tool.
    pub fn plan_snapshot(&self) -> Option<PlanRecord> {
        if let Some(plan) = &self.plan_tool {
            return plan.plan_snapshot();
        }
        self.tools.values().find_map(|t| t.plan_snapshot())
    }

    /// Restore a plan into the plan tool (or the first tool that supports it).
    pub fn set_plan(&self, plan: Option<PlanRecord>) {
        if let Some(plan_tool) = &self.plan_tool {
            plan_tool.set_plan(plan);
            return;
        }
        for tool in self.tools.values() {
            if tool.definition().name == "plan" {
                // Non-PlanTool implementations are stateless; nothing to restore.
                break;
            }
        }
    }
}

/// Internal builder to construct a registry with a preset plan (used by tests
/// and by `ToolRegistry::core()` consumers that restore session state).
impl ToolRegistry {
    pub fn with_plan(plan: Option<PlanRecord>) -> Self {
        let plan_tool = Arc::new(PlanTool::with_plan(plan));
        let background = BackgroundTaskManager::new();
        let capability = CapabilitySearchTool::new_empty();
        let shared_catalog = capability.shared_catalog();
        let mut registry = Self {
            tools: Arc::new(BTreeMap::new()),
            deferred: Arc::new(BTreeSet::new()),
            shared_tools: Arc::new(RwLock::new(BTreeMap::new())),
            catalog: Arc::clone(&shared_catalog),
            plan_tool: Some(Arc::clone(&plan_tool)),
            background: background.clone(),
        };
        let tools: Vec<Arc<dyn ToolTrait>> = vec![
            Arc::new(ReadTool::new()),
            Arc::new(WriteTool::new()),
            Arc::new(EditTool::new()),
            Arc::new(GrepTool::new()),
            Arc::new(FindTool::new()),
            Arc::new(BashTool::with_background_manager(background.clone())),
            Arc::new(BgListTool::new(background.clone())),
            Arc::new(BgLogsTool::new(background.clone())),
            Arc::new(BgSendInputTool::new(background.clone())),
            Arc::new(BgKillTool::new(background)),
            Arc::new(WebSearchTool::new()),
            Arc::new(WebExtractTool::new()),
            Arc::new(LiteratureTool::new()),
            Arc::new(ExperimentsTool::new()),
            Arc::new(capability),
            Arc::clone(&plan_tool) as Arc<dyn ToolTrait>,
        ];
        for tool in tools {
            registry.register(tool);
        }
        registry
    }
}

/// Group key for compact deferred-tool index lines in the frozen system prompt.
fn deferred_group_key(name: &str, category: Option<String>) -> String {
    if let Some(rest) = name.strip_prefix("mcp_") {
        let server = rest.split('_').next().unwrap_or("mcp");
        return format!("mcp_{server}");
    }
    for prefix in ["browser_", "lsp_", "bridge_"] {
        if name.starts_with(prefix) {
            return prefix.trim_end_matches('_').to_string();
        }
    }
    category.unwrap_or_else(|| "other".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::test_cwd;
    use porcupine_core::ToolRisk;

    #[test]
    fn core_registers_all_tools_with_accurate_metadata() {
        let registry = ToolRegistry::core();
        let names = registry.names();
        let expected = [
            "bash",
            "bg_kill",
            "bg_list",
            "bg_logs",
            "bg_send_input",
            "capability_search",
            "edit",
            "experiments",
            "find",
            "grep",
            "literature",
            "plan",
            "read",
            "web_extract",
            "web_search",
            "write",
        ];
        assert_eq!(
            names,
            expected.iter().map(|s| s.to_string()).collect::<Vec<_>>()
        );

        let risks: BTreeMap<String, ToolRisk> = registry
            .definitions()
            .into_iter()
            .map(|d| (d.name.clone(), d.risk))
            .collect();
        assert_eq!(risks["read"], ToolRisk::ReadOnly);
        assert_eq!(risks["grep"], ToolRisk::ReadOnly);
        assert_eq!(risks["find"], ToolRisk::ReadOnly);
        assert_eq!(risks["web_search"], ToolRisk::ReadOnly);
        assert_eq!(risks["web_extract"], ToolRisk::ReadOnly);
        assert_eq!(risks["capability_search"], ToolRisk::ReadOnly);
        assert_eq!(risks["write"], ToolRisk::Mutating);
        assert_eq!(risks["edit"], ToolRisk::Mutating);
        assert_eq!(risks["bash"], ToolRisk::Mutating);
        assert_eq!(risks["plan"], ToolRisk::Mutating);

        for def in registry.definitions() {
            assert!(
                !def.description.is_empty(),
                "{} has empty description",
                def.name
            );
            assert_eq!(
                def.parameters.get("type").and_then(|v| v.as_str()),
                Some("object"),
                "{} parameters must be a JSON schema object",
                def.name
            );
            assert!(
                def.parameters
                    .get("properties")
                    .map(|p| p.is_object())
                    .unwrap_or(false),
                "{} parameters need a properties object",
                def.name
            );
            assert!(
                def.parameters
                    .get("required")
                    .map(|p| p.is_array())
                    .unwrap_or(false),
                "{} parameters need a required array",
                def.name
            );
            assert!(
                [
                    "filesystem",
                    "search",
                    "execution",
                    "plan",
                    "research",
                    "meta"
                ]
                .contains(&def.category.as_str()),
                "{} has invalid category `{}`",
                def.name,
                def.category
            );
        }
        // read/grep/find are the read-only trio
        assert!(registry.get("read").unwrap().read_only());
        assert!(!registry.get("write").unwrap().read_only());
    }

    #[tokio::test]
    async fn new_is_empty_and_execute_missing_is_tool_not_found() {
        let registry = ToolRegistry::new();
        assert!(registry.names().is_empty());
        assert!(!registry.contains("read"));
        assert!(registry.get("read").is_none());
        assert!(registry.definitions().is_empty());
        let ctx = test_cwd(std::path::Path::new("."));
        let err = registry
            .execute("read", serde_json::json!({"path": "x"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, PorcupineError::ToolNotFound(_)));
    }

    #[test]
    fn default_is_core() {
        let registry = ToolRegistry::default();
        assert!(registry.contains("bash"));
        assert_eq!(registry.names().len(), 16);
    }

    #[tokio::test]
    async fn register_adds_tool_and_updates_capability_catalog() {
        struct DemoTool;
        #[async_trait::async_trait]
        impl ToolTrait for DemoTool {
            fn definition(&self) -> ToolDefinition {
                ToolDefinition {
                    name: "demo".to_string(),
                    description: "A demonstration widget tool".to_string(),
                    parameters: crate::util::object_schema(serde_json::json!({}), &[]),
                    risk: ToolRisk::ReadOnly,
                    category: "meta".to_string(),
                }
            }
            async fn execute(
                &self,
                _args: serde_json::Value,
                _ctx: &ToolContext,
            ) -> Result<ToolOutput> {
                Ok(ToolOutput::ok("demo"))
            }
        }
        let mut registry = ToolRegistry::new();
        registry.register(Arc::new(crate::bash::BashTool::new()));
        registry.register(Arc::new(DemoTool));
        registry.register(Arc::new(CapabilitySearchTool::new_empty()));
        assert!(registry.contains("bash"));
        assert!(registry.contains("demo"));
        let ctx = test_cwd(std::path::Path::new("."));
        let out = registry
            .execute(
                "capability_search",
                serde_json::json!({"action": "search", "query": "widget"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.content.contains("tool  demo"), "{}", out.content);
    }

    #[tokio::test]
    async fn execute_dispatches_to_tool_and_plan_state_is_shared() {
        let registry = ToolRegistry::core();
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_cwd(tmp.path());
        let read = registry
            .execute("read", serde_json::json!({"path": "missing.txt"}), &ctx)
            .await
            .unwrap();
        assert!(read.is_error);

        let created = registry
            .execute(
                "plan",
                serde_json::json!({"action": "create", "goal": "g", "steps": ["a"]}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(created.plan.is_some());
        let snapshot = registry
            .plan_snapshot()
            .expect("plan snapshot after create");
        assert_eq!(snapshot.goal, "g");
        assert_eq!(snapshot.steps.len(), 1);

        registry.set_plan(None);
        assert!(registry.plan_snapshot().is_none());
        registry.set_plan(Some(snapshot.clone()));
        assert_eq!(registry.plan_snapshot().unwrap().goal, "g");
    }

    #[tokio::test]
    async fn capability_search_lists_all_core_tools() {
        let registry = ToolRegistry::core();
        let ctx = test_cwd(std::path::Path::new("."));
        let out = registry
            .execute(
                "capability_search",
                serde_json::json!({"action": "list", "kind": "tool", "limit": 50}),
                &ctx,
            )
            .await
            .unwrap();
        let meta = out.metadata.clone().unwrap();
        assert_eq!(meta["tools"], 16, "{}", out.content);
        for name in registry.names() {
            assert!(
                out.content.contains(&format!("- {name} [")),
                "missing {name} in capability list:\n{}",
                out.content
            );
        }
    }
}
