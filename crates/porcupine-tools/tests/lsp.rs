//! Integration tests for the native LSP client.
//!
//! Each test drives `LspManager` against `tests/fixtures/mock_lsp.py`, a tiny
//! scripted language server, so no real language server is needed.

use porcupine_core::{LspConfig, ToolTrait};
use porcupine_tools::fs::{EditTool, WriteTool};
use porcupine_tools::lsp::{
    format_diagnostics_block, lsp_tools, LspDiagnostic, LspManager, LspSeverity,
};
use porcupine_tools::ToolRegistry;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Absolute path of the mock language server fixture.
fn mock_server() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let path = manifest.join("tests/fixtures/mock_lsp.py");
    assert!(path.exists(), "missing fixture at {}", path.display());
    path
}

/// `LspConfig` wiring the `py` language to the mock server.
fn mock_config() -> LspConfig {
    let mut servers = BTreeMap::new();
    servers.insert(
        "py".to_string(),
        vec![
            "python3".to_string(),
            mock_server().to_string_lossy().to_string(),
        ],
    );
    LspConfig {
        enabled: true,
        diagnostic_timeout_ms: 1500,
        servers,
    }
}

fn manager() -> Arc<LspManager> {
    LspManager::new(mock_config())
}

/// `ToolContext` rooted at a temp directory.
fn ctx(dir: &Path) -> porcupine_core::ToolContext {
    porcupine_core::ToolContext::new("lsp-test-session", dir).with_home_dir(dir)
}

/// Registry carrying the four LSP tools (plus the default core tools).
fn registry_with_lsp(manager: Arc<LspManager>) -> ToolRegistry {
    let mut registry = ToolRegistry::core();
    for tool in lsp_tools(manager) {
        registry.register(tool);
    }
    registry
}

fn tool_names(registry: &ToolRegistry) -> Vec<String> {
    registry.names()
}

#[tokio::test]
async fn edit_tool_reports_diagnostics_and_clears_them() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("mod.py");
    std::fs::write(&file, "def clean():\n    return 1\n").unwrap();

    let manager = manager();
    let tool = EditTool::with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());

    let out = tool
        .execute(
            serde_json::json!({
                "path": "mod.py",
                "old_text": "def clean():\n    return 1",
                "new_text": "def clean():\n    BROKEN = 1",
            }),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("[LSP diagnostics: 1 error"),
        "expected an LSP diagnostics block:\n{}",
        out.content
    );
    assert!(
        out.content
            .contains("mod.py:2:3 error: mock broken identifier"),
        "expected the 2:3 error line:\n{}",
        out.content
    );

    // A second edit removing BROKEN clears the error.
    let out2 = tool
        .execute(
            serde_json::json!({
                "path": "mod.py",
                "old_text": "    BROKEN = 1",
                "new_text": "    VALUE = 1",
            }),
            &context,
        )
        .await
        .unwrap();
    assert!(!out2.is_error, "{}", out2.content);
    assert!(
        !out2.content.contains("error:"),
        "diagnostics should be cleared:\n{}",
        out2.content
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn write_tool_reports_warning_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let manager = manager();
    let tool = WriteTool::with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());

    let out = tool
        .execute(
            serde_json::json!({"path": "warn.py", "content": "WARNME = 1\n"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("1 warning"),
        "expected a warning diagnostics block:\n{}",
        out.content
    );
    assert!(
        out.content.contains("mock warning marker"),
        "expected the warning message:\n{}",
        out.content
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn plain_write_and_edit_tools_do_not_touch_lsp() {
    let tmp = tempfile::tempdir().unwrap();
    let context = ctx(tmp.path());

    let out = WriteTool::new()
        .execute(
            serde_json::json!({"path": "plain.py", "content": "BROKEN = 1\n"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        !out.content.contains("LSP diagnostics"),
        "no LSP manager is attached, so no diagnostics block:\n{}",
        out.content
    );

    let out = EditTool::new()
        .execute(
            serde_json::json!({"path": "plain.py", "old_text": "BROKEN", "new_text": "FINE"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(!out.content.contains("LSP diagnostics"), "{}", out.content);
}

#[tokio::test]
async fn lsp_tools_are_registered_and_answer() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("probe.py");
    std::fs::write(&file, "VALUE = 1\nBROKEN = 2\n").unwrap();
    let manager = manager();
    let registry = registry_with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());

    let names = tool_names(&registry);
    for expected in [
        "lsp_diagnostics",
        "lsp_definition",
        "lsp_references",
        "lsp_hover",
    ] {
        assert!(
            names.iter().any(|n| n == expected),
            "missing tool {expected} in {names:?}"
        );
        let tool = registry.get(expected).expect("registered");
        assert!(tool.read_only(), "{expected} must be read-only");
    }

    let diag = registry
        .execute(
            "lsp_diagnostics",
            serde_json::json!({"path": "probe.py"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!diag.is_error, "{}", diag.content);
    assert!(
        diag.content.contains("[LSP diagnostics: 1 error"),
        "{}",
        diag.content
    );
    assert!(diag.content.contains(":2:3 error:"), "{}", diag.content);

    // 1-based input (2, 3) -> LSP (1, 2) -> displayed back as line 2 col 3.
    let definition = registry
        .execute(
            "lsp_definition",
            serde_json::json!({"path": "probe.py", "line": 2, "column": 3}),
            &context,
        )
        .await
        .unwrap();
    assert!(!definition.is_error, "{}", definition.content);
    assert!(
        definition.content.contains("probe.py:2:3"),
        "{}",
        definition.content
    );

    let references = registry
        .execute(
            "lsp_references",
            serde_json::json!({"path": "probe.py", "line": 2, "column": 3}),
            &context,
        )
        .await
        .unwrap();
    assert!(!references.is_error, "{}", references.content);
    let lines: Vec<&str> = references.content.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "expected 2 references:\n{}",
        references.content
    );
    assert!(lines[0].contains("probe.py:2:3"), "{}", references.content);
    assert!(lines[1].contains("probe.py:4:1"), "{}", references.content);

    let hover = registry
        .execute(
            "lsp_hover",
            serde_json::json!({"path": "probe.py", "line": 2, "column": 3}),
            &context,
        )
        .await
        .unwrap();
    assert!(!hover.is_error, "{}", hover.content);
    assert_eq!(hover.content.trim(), "mock hover info");

    manager.shutdown().await;
}

#[tokio::test]
async fn lsp_diagnostics_without_path_lists_open_documents() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("open.py");
    std::fs::write(&file, "BROKEN = 1\n").unwrap();
    let manager = manager();
    let registry = registry_with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());

    // Before anything is open there is nothing to report.
    let empty = registry
        .execute("lsp_diagnostics", serde_json::json!({}), &context)
        .await
        .unwrap();
    assert!(!empty.is_error, "{}", empty.content);
    assert!(
        empty.content.contains("no open LSP documents"),
        "{}",
        empty.content
    );

    // Opening the document through the hook makes it visible.
    let _ = manager.diagnostics_for_file(&file, "BROKEN = 1\n").await;
    let some = registry
        .execute("lsp_diagnostics", serde_json::json!({}), &context)
        .await
        .unwrap();
    assert!(!some.is_error, "{}", some.content);
    assert!(
        some.content.contains("[LSP diagnostics: 1 error"),
        "{}",
        some.content
    );

    manager.shutdown().await;
}

#[tokio::test]
async fn missing_server_is_disabled_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("any.py");
    std::fs::write(&file, "BROKEN = 1\n").unwrap();

    let mut servers = BTreeMap::new();
    servers.insert(
        "py".to_string(),
        vec!["definitely-not-a-real-lsp-binary-xyz".to_string()],
    );
    let manager = LspManager::new(LspConfig {
        enabled: true,
        diagnostic_timeout_ms: 400,
        servers,
    });

    let diags = manager.diagnostics_for_file(&file, "BROKEN = 1\n").await;
    assert!(diags.is_empty(), "expected no diagnostics, got {diags:?}");

    let statuses = manager.statuses().await;
    let py = statuses
        .iter()
        .find(|s| s.language == "py")
        .expect("py status row");
    assert!(!py.running);
    assert!(
        py.detail.contains("not installed"),
        "expected a not-installed detail: {:?}",
        py.detail
    );

    let registry = registry_with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());
    let out = registry
        .execute(
            "lsp_diagnostics",
            serde_json::json!({"path": "any.py"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(
        out.content.contains("no diagnostics"),
        "expected a clean no-diagnostics message:\n{}",
        out.content
    );

    // Position queries surface a clean error instead of hanging.
    let def = registry
        .execute(
            "lsp_definition",
            serde_json::json!({"path": "any.py", "line": 1, "column": 1}),
            &context,
        )
        .await
        .unwrap();
    assert!(def.is_error, "{}", def.content);
    assert!(def.content.contains("not installed"), "{}", def.content);

    manager.shutdown().await;
}

#[tokio::test]
async fn disabled_config_reports_a_clean_message() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("off.py");
    std::fs::write(&file, "BROKEN = 1\n").unwrap();
    let manager = LspManager::new(LspConfig {
        enabled: false,
        ..mock_config()
    });

    assert!(!manager.enabled());
    assert!(manager
        .diagnostics_for_file(&file, "BROKEN = 1\n")
        .await
        .is_empty());
    let statuses = manager.statuses().await;
    assert_eq!(statuses.len(), 1);
    assert!(
        statuses[0].detail.contains("lsp.enabled=false"),
        "{statuses:?}"
    );

    let registry = registry_with_lsp(Arc::clone(&manager));
    let context = ctx(tmp.path());
    for (name, args) in [
        ("lsp_diagnostics", serde_json::json!({"path": "off.py"})),
        (
            "lsp_definition",
            serde_json::json!({"path": "off.py", "line": 1, "column": 1}),
        ),
        (
            "lsp_references",
            serde_json::json!({"path": "off.py", "line": 1, "column": 1}),
        ),
        (
            "lsp_hover",
            serde_json::json!({"path": "off.py", "line": 1, "column": 1}),
        ),
    ] {
        let out = registry.execute(name, args, &context).await.unwrap();
        assert!(!out.is_error, "{name}: {}", out.content);
        assert!(
            out.content
                .contains("LSP is disabled (settings.json lsp.enabled=false)"),
            "{name}: {}",
            out.content
        );
    }

    // A write through a disabled manager still succeeds with no block.
    let out = WriteTool::with_lsp(Arc::clone(&manager))
        .execute(
            serde_json::json!({"path": "off2.py", "content": "BROKEN = 1\n"}),
            &context,
        )
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(!out.content.contains("LSP diagnostics"), "{}", out.content);
}

#[tokio::test]
async fn shutdown_stops_the_server_promptly() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("bye.py");
    std::fs::write(&file, "VALUE = 1\n").unwrap();
    let manager = manager();

    let _ = manager.diagnostics_for_file(&file, "VALUE = 1\n").await;
    let before = manager.statuses().await;
    let py = before.iter().find(|s| s.language == "py").expect("py row");
    assert!(py.running, "server should be running: {:?}", py);

    let started = std::time::Instant::now();
    manager.shutdown().await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(5),
        "shutdown took {:?}",
        started.elapsed()
    );

    let after = manager.statuses().await;
    let py = after.iter().find(|s| s.language == "py").expect("py row");
    assert!(!py.running, "server should be stopped: {:?}", py);
}

#[tokio::test]
async fn diagnostics_for_file_survives_repeated_edits() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("loop.py");
    std::fs::write(&file, "VALUE = 1\n").unwrap();
    let manager = manager();

    // First touch opens the document, the rest go through didChange.
    let clean = manager.diagnostics_for_file(&file, "VALUE = 1\n").await;
    assert!(clean.is_empty(), "unexpected diagnostics: {clean:?}");

    let broken = manager
        .diagnostics_for_file(&file, "VALUE = 1\nBROKEN = 2\n")
        .await;
    assert_eq!(broken.len(), 1, "expected one diagnostic: {broken:?}");
    assert_eq!(broken[0].severity, LspSeverity::Error);
    assert_eq!(broken[0].line, 2);
    assert_eq!(broken[0].column, 3);
    assert_eq!(broken[0].message, "mock broken identifier");
    assert_eq!(broken[0].source.as_deref(), Some("mocklsp"));
    assert!(
        broken[0].file.ends_with("loop.py"),
        "expected the display path to end with loop.py: {}",
        broken[0].file
    );

    let cleared = manager.diagnostics_for_file(&file, "VALUE = 2\n").await;
    assert!(
        cleared.is_empty(),
        "expected cleared diagnostics: {cleared:?}"
    );

    manager.shutdown().await;
}

#[test]
fn format_diagnostics_block_matches_the_documented_shape() {
    let diags = vec![
        LspDiagnostic {
            file: "src/main.rs".to_string(),
            line: 12,
            column: 5,
            severity: LspSeverity::Error,
            message: "cannot find value `x`".to_string(),
            source: Some("rustc".to_string()),
        },
        LspDiagnostic {
            file: "src/lib.rs".to_string(),
            line: 3,
            column: 1,
            severity: LspSeverity::Warning,
            message: "unused variable".to_string(),
            source: None,
        },
        LspDiagnostic {
            file: "src/lib.rs".to_string(),
            line: 9,
            column: 2,
            severity: LspSeverity::Warning,
            message: "unused import".to_string(),
            source: None,
        },
        LspDiagnostic {
            file: "src/lib.rs".to_string(),
            line: 10,
            column: 2,
            severity: LspSeverity::Hint,
            message: "consider renaming".to_string(),
            source: None,
        },
    ];
    let block = format_diagnostics_block(&diags).expect("block");
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(lines[0], "[LSP diagnostics: 1 error, 2 warnings]");
    assert_eq!(
        lines[1],
        "  src/main.rs:12:5 error: cannot find value `x` (rustc)"
    );
    assert_eq!(lines[2], "  src/lib.rs:3:1 warning: unused variable");
    assert_eq!(lines[4], "  src/lib.rs:10:2 hint: consider renaming");
    assert_eq!(lines.len(), 5);
    assert!(format_diagnostics_block(&[]).is_none());
}

#[test]
fn format_diagnostics_block_caps_long_lists() {
    let diags: Vec<LspDiagnostic> = (0..25)
        .map(|i| LspDiagnostic {
            file: "a.rs".to_string(),
            line: i + 1,
            column: 1,
            severity: LspSeverity::Error,
            message: format!("error {i}"),
            source: None,
        })
        .collect();
    let block = format_diagnostics_block(&diags).expect("block");
    let lines: Vec<&str> = block.lines().collect();
    assert_eq!(lines[0], "[LSP diagnostics: 25 errors]");
    assert_eq!(lines.len(), 1 + 20 + 1);
    assert_eq!(lines[21], "  … 5 more");
}
