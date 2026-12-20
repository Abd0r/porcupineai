//! `porcupine-tools`: concrete tool implementations for the Porcupine agent
//! harness, plus the [`ToolRegistry`] that wires them together.
//!
//! Every tool implements [`porcupine_core::ToolTrait`] and returns either a
//! `ToolOutput` (with `is_error=true` for user-fixable problems) or a
//! `PorcupineError` for hard failures. Nothing here returns fake results:
//! filesystem, shell and network operations are real.
//!
//! Modules:
//! - [`fs`] — `read`, `write`, `edit`
//! - [`search`] — `grep`, `find`
//! - [`bash`] — `bash` (policy-checked, sandbox-aware, process-group lifecycle)
//! - [`plan`] — stateful `plan`
//! - [`websearch`], [`webextract`] — free web search cascade + text extraction
//! - [`literature`], [`experiments`] — durable JSONL research ledgers
//! - [`capability`] — `capability_search` over tool definitions + skills
//! - [`mcp_bridge`] — bridges MCP servers' tools into `ToolTrait` implementations
//! - [`registry`] — [`ToolRegistry`]
//! - [`util`] — shared argument/path helpers

pub mod ask_question;
pub mod background;
pub mod bash;
pub mod browser;
pub mod capability;
pub mod computer_use;
pub mod experiments;
pub mod fs;
pub mod invoke_tool;
pub mod literature;
pub mod lsp;
pub mod mcp_bridge;
pub mod memory;
pub mod notebook;
pub mod plan;
pub mod projects;
pub mod registry;
pub mod repo_map;
pub mod search;
pub mod session_search;
pub mod show_markdown;
pub mod stacks;
pub mod tasks;
pub mod util;
pub mod visualize;
pub mod webextract;
pub mod websearch;

pub use background::{
    BackgroundTaskEvent, BackgroundTaskManager, BackgroundTaskStatus, BackgroundTaskSummary,
    BgKillTool, BgListTool, BgLogsTool, BgSendInputTool, DEFAULT_AUTO_BACKGROUND_MS,
};
pub use bash::BashTool;
pub use browser::{browser_tools, BrowserExtractTool, BrowserNavigateTool, BrowserScreenshotTool, BrowserSession};
pub use capability::{CapabilitySearchTool, SkillEntry, SKILLS};
pub use computer_use::ComputerUseTool;
pub use notebook::NotebookReadTool;
pub use visualize::VisualizeTool;
pub use experiments::{ExperimentLedger, ExperimentsTool, RunRecord};
pub use fs::{EditTool, ReadTool, WriteTool};
pub use invoke_tool::InvokeTool;
pub use literature::{
    format_bibtex, parse_arxiv_atom, parse_crossref_works, parse_openalex_works, LiteratureStore,
    LiteratureTool, Reference,
};
pub use mcp_bridge::{
    annotations_read_only, flatten_mcp_result, mcp_tool_name, sanitize_identifier, tool_allowed,
    McpInvoker, McpTool,
};
pub use plan::PlanTool;
pub use registry::ToolRegistry;
pub use repo_map::{build_repo_map, RepoMapTool, DEFAULT_REPO_MAP_CHARS};
pub use search::{FindTool, GrepTool};
pub use webextract::WebExtractTool;
pub use websearch::{
    parse_brave_json, parse_ddg_html, parse_ddg_instant_json, parse_mojeek_html,
    parse_searxng_json, parse_wikipedia_json, strip_html, SearchResult, WebSearchTool,
};

/// Crate version string (matches `CARGO_PKG_VERSION`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Convenience: the names of every tool registered by [`ToolRegistry::core`].
pub fn core_tool_names() -> Vec<&'static str> {
    vec![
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
    ]
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use crate::util::test_cwd;
    use porcupine_core::InteractionMode;
    use porcupine_core::{ApprovalCallback, ApprovalDecision, ApprovalRequest, ToolOutput};
    use std::sync::Arc;

    struct AllowAll;
    #[async_trait::async_trait]
    impl ApprovalCallback for AllowAll {
        async fn request_approval(&self, _r: ApprovalRequest) -> ApprovalDecision {
            ApprovalDecision::Approve
        }
    }

    async fn run(
        registry: &ToolRegistry,
        name: &str,
        args: serde_json::Value,
        ctx: &porcupine_core::ToolContext,
    ) -> ToolOutput {
        registry.execute(name, args, ctx).await.unwrap()
    }

    #[tokio::test]
    async fn end_to_end_write_read_edit_grep_find_flow() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path())
            .with_home_dir(tmp.path())
            .with_approval(Arc::new(AllowAll));

        let w = run(
            &registry,
            "write",
            serde_json::json!({"path": "project/src/main.rs", "content": "fn main() {\n    let x = 1;\n}\n"}),
            &ctx,
        )
        .await;
        assert!(!w.is_error, "{}", w.content);

        let r = run(
            &registry,
            "read",
            serde_json::json!({"path": "project/src/main.rs"}),
            &ctx,
        )
        .await;
        assert!(!r.is_error);
        assert!(r.content.contains("let x = 1;"));

        let e = run(
            &registry,
            "edit",
            serde_json::json!({"path": "project/src/main.rs", "old_text": "let x = 1;", "new_text": "let x = 2;"}),
            &ctx,
        )
        .await;
        assert!(!e.is_error, "{}", e.content);
        assert!(e.content.contains("+1"));

        let g = run(
            &registry,
            "grep",
            serde_json::json!({"pattern": "let x ="}),
            &ctx,
        )
        .await;
        assert!(g.content.contains("project/src/main.rs:2"), "{}", g.content);

        let f = run(
            &registry,
            "find",
            serde_json::json!({"pattern": "**/*.rs"}),
            &ctx,
        )
        .await;
        assert!(f.content.contains("project/src/main.rs"), "{}", f.content);

        // bash sees the same files
        let b = run(
            &registry,
            "bash",
            serde_json::json!({"command": "cat project/src/main.rs"}),
            &ctx,
        )
        .await;
        assert!(!b.is_error, "{}", b.content);
        assert!(b.content.contains("let x = 2;"));
    }

    #[tokio::test]
    async fn ask_mode_blocks_writes_without_approval_callback() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path())
            .with_home_dir(tmp.path())
            .with_mode(InteractionMode::Ask);
        let res = registry
            .execute(
                "write",
                serde_json::json!({"path": "x.txt", "content": "no"}),
                &ctx,
            )
            .await;
        match res {
            Err(err) => assert!(matches!(
                err,
                porcupine_core::PorcupineError::ApprovalDenied(_)
            )),
            Ok(out) => panic!("expected denial, got: {}", out.content),
        }
        assert!(!tmp.path().join("x.txt").exists());
    }

    #[tokio::test]
    async fn plan_and_capability_are_wired_through_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path()).with_home_dir(tmp.path());

        let created = run(
            &registry,
            "plan",
            serde_json::json!({"action": "create", "goal": "integration", "steps": ["one", "two"]}),
            &ctx,
        )
        .await;
        assert!(!created.is_error);
        assert!(created.content.contains("PLAN [pending] integration"));
        assert_eq!(registry.plan_snapshot().unwrap().total(), 2);

        let verified = run(
            &registry,
            "plan",
            serde_json::json!({"action": "verify", "step": "1", "evidence": ["test passed"]}),
            &ctx,
        )
        .await;
        assert!(!verified.is_error, "{}", verified.content);

        let search = run(
            &registry,
            "capability_search",
            serde_json::json!({"action": "search", "query": "plan"}),
            &ctx,
        )
        .await;
        assert!(search.content.contains("tool  plan"), "{}", search.content);
        assert!(
            search.content.contains("skill planning"),
            "{}",
            search.content
        );
    }

    #[tokio::test]
    async fn experiments_and_literature_share_home_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path()).with_home_dir(tmp.path());

        let a = run(
            &registry,
            "experiments",
            serde_json::json!({"action": "append", "name": "exp", "metrics": {"acc": 0.5}}),
            &ctx,
        )
        .await;
        assert!(!a.is_error, "{}", a.content);
        let b = run(
            &registry,
            "experiments",
            serde_json::json!({"action": "append", "name": "exp", "metrics": {"acc": 0.75}}),
            &ctx,
        )
        .await;
        assert!(!b.is_error, "{}", b.content);
        let cmp = run(
            &registry,
            "experiments",
            serde_json::json!({"action": "compare", "name": "exp"}),
            &ctx,
        )
        .await;
        assert!(cmp.content.contains("+50.0%"), "{}", cmp.content);

        let lit = run(
            &registry,
            "literature",
            serde_json::json!({"action": "add", "title": "A Paper", "doi": "10.1/ABC", "grade": "A"}),
            &ctx,
        )
        .await;
        assert!(!lit.is_error, "{}", lit.content);
        let list = run(
            &registry,
            "literature",
            serde_json::json!({"action": "list"}),
            &ctx,
        )
        .await;
        assert!(list.content.contains("A Paper"));

        assert!(tmp.path().join("experiments.jsonl").exists());
        assert!(tmp.path().join("literature.jsonl").exists());
    }

    #[test]
    fn version_and_core_names_are_consistent() {
        let registry = ToolRegistry::core();
        let mut names = registry.names();
        let mut expected: Vec<String> = core_tool_names()
            .into_iter()
            .map(|s| s.to_string())
            .collect();
        names.sort();
        expected.sort();
        assert_eq!(names, expected);
        assert!(!VERSION.is_empty());
    }

    #[tokio::test]
    async fn bash_tool_group_kill_works_through_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path())
            .with_home_dir(tmp.path())
            .with_approval(Arc::new(AllowAll));
        let out = run(
            &registry,
            "bash",
            serde_json::json!({"command": "sleep 30", "timeout_ms": 250}),
            &ctx,
        )
        .await;
        assert!(out.is_error);
        assert_eq!(out.metadata.unwrap()["timed_out"], true);
    }

    #[tokio::test]
    async fn bash_auto_backgrounds_long_command_and_supports_bg_tools() {
        let tmp = tempfile::tempdir().unwrap();
        let registry = ToolRegistry::core();
        let ctx = test_cwd(tmp.path())
            .with_home_dir(tmp.path())
            .with_approval(Arc::new(AllowAll));

        // Simulate >10s threshold with auto_background_ms = 120ms on a slower command
        let out = run(
            &registry,
            "bash",
            serde_json::json!({
                "command": "echo boot-line; sleep 2; echo done-line",
                "auto_background_ms": 120,
                "timeout_ms": 15000
            }),
            &ctx,
        )
        .await;
        assert!(!out.is_error, "{}", out.content);
        let meta = out.metadata.expect("metadata");
        assert_eq!(meta["backgrounded"], true);
        let task_id = meta["task_id"].as_str().expect("task_id").to_string();

        // bg_list reports it running
        let list = run(&registry, "bg_list", serde_json::json!({}), &ctx).await;
        assert!(!list.is_error);
        assert!(list.content.contains(&task_id));

        // bg_logs shows output so far
        let logs = run(
            &registry,
            "bg_logs",
            serde_json::json!({"id": &task_id}),
            &ctx,
        )
        .await;
        assert!(!logs.is_error);
        assert!(logs.content.contains("boot-line"));

        // bg_kill cleanly terminates the process group
        let killed = run(
            &registry,
            "bg_kill",
            serde_json::json!({"id": &task_id}),
            &ctx,
        )
        .await;
        assert!(!killed.is_error);
        assert!(killed.content.contains("killed"));

        // Interactive stdin via bg_send_input on `cat`
        let cat = run(
            &registry,
            "bash",
            serde_json::json!({"command": "cat", "background": true}),
            &ctx,
        )
        .await;
        assert!(!cat.is_error);
        let cat_id = cat.metadata.unwrap()["task_id"]
            .as_str()
            .unwrap()
            .to_string();
        let sent = run(
            &registry,
            "bg_send_input",
            serde_json::json!({"id": &cat_id, "input": "hello-bg"}),
            &ctx,
        )
        .await;
        assert!(!sent.is_error, "{}", sent.content);
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let cat_logs = run(
            &registry,
            "bg_logs",
            serde_json::json!({"id": &cat_id}),
            &ctx,
        )
        .await;
        assert!(
            cat_logs.content.contains("hello-bg"),
            "{}",
            cat_logs.content
        );
        let _ = run(
            &registry,
            "bg_kill",
            serde_json::json!({"id": &cat_id}),
            &ctx,
        )
        .await;
    }
}
