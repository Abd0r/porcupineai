//! End-to-end tests for the native runtime extension loader.
//!
//! Every fixture extension is a real directory with a real `extension.json`
//! and real `sh` scripts, so the JSON stdin/stdout protocol, timeouts and
//! failure modes are exercised for real. All state lives in `tempfile`
//! directories; `$PORCUPINE_RS_HOME` is never touched.

use porcupine_agent::extensions::ExtensionManager;
use porcupine_core::config::{Config, ExtensionsConfig};
use porcupine_core::{ToolContext, ToolOutput, ToolTrait};
use porcupine_tools::ToolRegistry;
use std::path::Path;

fn script(path: &Path, body: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, body).unwrap();
}

fn manifest(dir: &Path, json: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("extension.json"), json).unwrap();
}

fn config_with_extensions(home: &Path, cwd: &Path, enabled: bool) -> Config {
    Config {
        home_dir: home.to_path_buf(),
        cwd: cwd.to_path_buf(),
        extensions: ExtensionsConfig {
            enabled,
            dirs: Vec::new(),
            hook_timeout_ms: None,
        },
        ..Config::default()
    }
}

fn ctx(cwd: &Path, home: &Path) -> ToolContext {
    ToolContext::new("ext-test-session", cwd).with_home_dir(home)
}

/// Fixture 1: a rich extension with an echo tool, a plain-text tool, a
/// failing tool, a slow tool, all four hooks and a command.
fn write_rich_extension(home: &Path) {
    let dir = home.join("extensions/rich");
    script(
        &dir.join("hooks/tool_echo.sh"),
        r#"#!/bin/sh
payload=$(cat)
printf '{"output":"%s","is_error":false}\n' "$(printf '%s' "$payload" | sed 's/^/ECHO:/')"
"#,
    );
    script(
        &dir.join("hooks/tool_plain.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'plain stdout line\\n'\n",
    );
    script(
        &dir.join("hooks/tool_fail.sh"),
        "#!/bin/sh\necho 'boom' >&2\nexit 3\n",
    );
    script(
        &dir.join("hooks/tool_slow.sh"),
        "#!/bin/sh\nsleep 5\necho never\n",
    );
    script(
        &dir.join("hooks/tool_echo_json.sh"),
        r#"#!/bin/sh
payload=$(cat)
printf '{"output":"ENVELOPE-ERROR","is_error":true}\n'
"#,
    );
    script(
        &dir.join("hooks/start.sh"),
        r#"#!/bin/sh
payload=$(cat)
printf 'session-start:%s' "$payload"
"#,
    );
    script(
        &dir.join("hooks/before.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'before-ok'\n",
    );
    script(
        &dir.join("hooks/after.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'after-ok'\n",
    );
    script(
        &dir.join("hooks/turn_end_fail.sh"),
        "#!/bin/sh\ncat > /dev/null\necho 'turn end exploded' >&2\nexit 1\n",
    );
    script(
        &dir.join("hooks/cmd_hello.sh"),
        r#"#!/bin/sh
payload=$(cat)
printf 'hello:%s' "$payload"
"#,
    );
    manifest(
        &dir,
        r#"{
          "name": "rich",
          "version": "1.2.3",
          "description": "Fixture extension with tools, hooks and a command",
          "tools": [
            { "name": "ext_echo", "description": "Echo the arguments envelope",
              "parameters": { "type": "object", "properties": { "text": { "type": "string" } }, "required": ["text"] },
              "command": ["sh", "hooks/tool_echo.sh"], "timeout_ms": 5000, "read_only": true },
            { "name": "ext_plain", "description": "Plain stdout fallback",
              "command": ["sh", "hooks/tool_plain.sh"], "timeout_ms": 5000 },
            { "name": "ext_fail", "description": "Always exits non-zero",
              "command": ["sh", "hooks/tool_fail.sh"], "timeout_ms": 5000 },
            { "name": "ext_slow", "description": "Sleeps past its timeout",
              "command": ["sh", "hooks/tool_slow.sh"], "timeout_ms": 150 },
            { "name": "ext_envelope_error", "description": "Reports is_error in the JSON envelope",
              "command": ["sh", "hooks/tool_echo_json.sh"], "timeout_ms": 5000 }
          ],
          "hooks": {
            "on_session_start": ["sh", "hooks/start.sh"],
            "on_before_tool": ["sh", "hooks/before.sh"],
            "on_after_tool": ["sh", "hooks/after.sh"],
            "on_turn_end": ["sh", "hooks/turn_end_fail.sh"]
          },
          "commands": [
            { "name": "hello", "description": "say hi", "command": ["sh", "hooks/cmd_hello.sh"] }
          ]
        }"#,
    );
}

/// Fixture 2: a second extension contributing one tool + colliding command.
fn write_alpha_extension(home: &Path) {
    let dir = home.join("extensions/alpha");
    script(
        &dir.join("hooks/tool_zeta.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf '{\"output\":\"alpha-ok\",\"is_error\":false}'\n",
    );
    script(
        &dir.join("hooks/cmd_dup.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'alpha-command'\n",
    );
    manifest(
        &dir,
        r#"{
          "name": "alpha",
          "version": "0.1.0",
          "description": "Second fixture extension (sorts before `rich`)",
          "tools": [
            { "name": "ext_alpha", "description": "Zeta tool",
              "command": ["sh", "hooks/tool_zeta.sh"], "timeout_ms": 5000 }
          ],
          "commands": [
            { "name": "hello", "description": "collides with rich:hello (this one wins: sorts first)", "command": ["sh", "hooks/cmd_dup.sh"] }
          ]
        }"#,
    );
}

#[test]
fn load_all_loads_manifests_and_lists_infos() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);
    write_alpha_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);

    assert!(!manager.is_empty());
    assert!(!manager.is_disabled());
    let infos = manager.list();
    let names: Vec<&str> = infos.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "rich"], "sorted by name: {names:?}");

    let rich = manager.get("rich").unwrap();
    assert_eq!(rich.version, "1.2.3");
    assert!(rich.description.contains("Fixture extension"));
    assert_eq!(rich.path, home.join("extensions/rich"));
    assert_eq!(
        rich.tools,
        vec![
            "ext_echo",
            "ext_plain",
            "ext_fail",
            "ext_slow",
            "ext_envelope_error"
        ]
    );
    assert_eq!(
        rich.hooks,
        vec![
            "on_after_tool",
            "on_before_tool",
            "on_session_start",
            "on_turn_end"
        ]
    );
    // Both extensions keep their `hello` command; `alpha` sorts first so the
    // bare `/hello` resolves to it, while `/rich:hello` still works.
    assert_eq!(rich.commands, vec!["hello"]);
    assert_eq!(manager.get("alpha").unwrap().commands, vec!["hello"]);
    assert_eq!(manager.commands().len(), 2);

    // The collision is recorded, not fatal.
    let errors = manager.errors();
    assert!(
        errors.iter().any(|e| e.contains("shadows the command")),
        "{errors:?}"
    );
}

#[test]
fn disabled_config_loads_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, false);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    assert!(manager.is_empty());
    assert!(manager.is_disabled());
    assert!(manager.list().is_empty());
    assert!(manager.tools().is_empty());
    assert!(manager.commands().is_empty());
}

#[tokio::test]
async fn tools_execute_end_to_end_through_the_registry() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let mut registry = ToolRegistry::core();
    manager.register_tools_into(&mut registry);
    assert!(registry.contains("ext_echo"));
    assert!(registry.contains("ext_plain"));
    assert!(!registry.contains("ext_alpha"));
    // Core tools survive registration.
    assert!(registry.contains("bash"));

    let context = ctx(&cwd, &home);

    // JSON envelope round trip: the payload carries the tool name + arguments.
    let out: ToolOutput = registry
        .execute("ext_echo", serde_json::json!({"text": "hi"}), &context)
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert!(out.content.contains("ECHO:"), "{}", out.content);
    assert!(
        out.content.contains("\"tool\":\"ext_echo\""),
        "{}",
        out.content
    );
    assert!(out.content.contains("\"text\":\"hi\""), "{}", out.content);

    // Plain stdout fallback.
    let plain = registry
        .execute("ext_plain", serde_json::json!({}), &context)
        .await
        .unwrap();
    assert!(!plain.is_error, "{}", plain.content);
    assert_eq!(plain.content, "plain stdout line");

    // Non-zero exit -> error output, never a panic.
    let failed = registry
        .execute("ext_fail", serde_json::json!({}), &context)
        .await
        .unwrap();
    assert!(failed.is_error, "{}", failed.content);
    assert!(
        failed.content.contains("exit status 3"),
        "{}",
        failed.content
    );
    assert!(failed.content.contains("boom"), "{}", failed.content);

    // JSON envelope with is_error: true is propagated.
    let env_err = registry
        .execute("ext_envelope_error", serde_json::json!({}), &context)
        .await
        .unwrap();
    assert!(env_err.is_error);
    assert_eq!(env_err.content, "ENVELOPE-ERROR");

    // Timeout: fail-closed well within the script's 5s sleep.
    let started = std::time::Instant::now();
    let slow = registry
        .execute("ext_slow", serde_json::json!({}), &context)
        .await
        .unwrap();
    let elapsed = started.elapsed();
    assert!(slow.is_error, "{}", slow.content);
    assert!(slow.content.contains("timed out"), "{}", slow.content);
    assert!(
        elapsed < std::time::Duration::from_secs(3),
        "timeout was not enforced: {elapsed:?}"
    );
}

#[test]
fn tool_definitions_expose_schema_and_risk() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let tools: Vec<std::sync::Arc<dyn ToolTrait>> = manager.tools();
    let echo = tools
        .iter()
        .find(|t| t.definition().name == "ext_echo")
        .expect("ext_echo");
    let def = echo.definition();
    assert_eq!(def.risk, porcupine_core::ToolRisk::ReadOnly);
    assert!(echo.read_only());
    assert_eq!(def.parameters["properties"]["text"]["type"], "string");
    assert_eq!(def.parameters["required"][0], "text");
    assert_eq!(def.category, "extension:rich");

    let plain = tools
        .iter()
        .find(|t| t.definition().name == "ext_plain")
        .expect("ext_plain");
    let def = plain.definition();
    assert_eq!(def.risk, porcupine_core::ToolRisk::Mutating);
    // Missing `parameters` defaults to a permissive object schema.
    assert_eq!(def.parameters, serde_json::json!({"type": "object"}));
}

#[tokio::test]
async fn lifecycle_hooks_run_with_context_json() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);

    let outcomes = manager
        .run_hook(
            "on_session_start",
            &serde_json::json!({"session_id": "sess-1", "reason": "startup"}),
        )
        .await;
    assert_eq!(outcomes.len(), 1);
    let o = &outcomes[0];
    assert_eq!(o.extension, "rich");
    assert_eq!(o.hook, "on_session_start");
    assert!(o.ok, "{:?}", o.error);
    assert!(o.output.contains("session-start:"), "{}", o.output);
    assert!(
        o.output.contains("\"hook\":\"on_session_start\""),
        "{}",
        o.output
    );
    assert!(
        o.output.contains("\"session_id\":\"sess-1\""),
        "{}",
        o.output
    );
    assert!(
        o.output.contains(&cwd.to_string_lossy().to_string()),
        "{}",
        o.output
    );

    let before = manager
        .run_hook("on_before_tool", &serde_json::json!({"tool": "read"}))
        .await;
    assert_eq!(before.len(), 1);
    assert!(before[0].ok);
    assert_eq!(before[0].output, "before-ok");

    let after = manager
        .run_hook("on_after_tool", &serde_json::json!({"tool": "read"}))
        .await;
    assert_eq!(after.len(), 1);
    assert!(after[0].ok);
    assert_eq!(after[0].output, "after-ok");

    // Failing hook: reported in the outcome, never panics.
    let turn: Vec<_> = manager
        .run_hook("on_turn_end", &serde_json::json!({"turn_index": 2}))
        .await;
    assert_eq!(turn.len(), 1);
    assert_eq!(turn[0].hook, "on_turn_end");
    assert!(!turn[0].ok);
    let err = turn[0].error.clone().unwrap_or_default();
    assert!(err.contains("exit status 1"), "{err}");
    assert!(err.contains("turn end exploded"), "{err}");

    // A hook nobody declares yields no outcomes and no errors.
    assert!(manager
        .run_hook("on_unknown_hook", &serde_json::json!({}))
        .await
        .is_empty());
}

#[tokio::test]
async fn context_overrides_manager_keys_in_hook_payload() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let outcomes = manager
        .run_hook("on_session_start", &serde_json::json!({"cwd": "/override"}))
        .await;
    assert_eq!(outcomes.len(), 1);
    assert!(
        outcomes[0].output.contains("/override"),
        "{}",
        outcomes[0].output
    );
    assert!(
        !outcomes[0]
            .output
            .contains(&cwd.to_string_lossy().to_string()),
        "context must win over the manager-provided cwd: {}",
        outcomes[0].output
    );
}

#[tokio::test]
async fn custom_command_receives_args_and_supports_namespacing() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);
    write_alpha_extension(&home);

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);

    // `alpha` sorts before `rich`, so the bare name resolves to `alpha`.
    let out = manager.run_command("hello", "world").await.unwrap();
    assert_eq!(out, "alpha-command");

    // `ext:name` reaches a shadowed command directly and delivers the args.
    let qualified = manager.run_command("rich:hello", "world").await.unwrap();
    assert!(qualified.starts_with("hello:"), "{qualified}");
    assert!(qualified.contains("\"command\":\"hello\""), "{qualified}");
    assert!(qualified.contains("\"args\":\"world\""), "{qualified}");
    assert!(qualified.contains("\"extension\":\"rich\""), "{qualified}");

    // Unknown command is an error, not a panic.
    let missing = manager.run_command("nope", "").await;
    assert!(missing.is_err());
    let msg = missing.unwrap_err().to_string();
    assert!(msg.contains("no extension command"), "{msg}");
}

#[tokio::test]
async fn untrusted_workspace_extensions_are_skipped_but_trusted_ones_load() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    let project_ext = cwd.join(".porcupine/extensions/project-local");
    script(
        &project_ext.join("hooks/tool_project.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf '{\"output\":\"project-ok\",\"is_error\":false}'\n",
    );
    manifest(
        &project_ext,
        r#"{
          "name": "project-local",
          "version": "0.0.1",
          "description": "Workspace extension",
          "tools": [
            { "name": "ext_project", "description": "Project tool",
              "command": ["sh", "hooks/tool_project.sh"], "timeout_ms": 5000 }
          ]
        }"#,
    );

    // Untrusted: nothing from the workspace is loaded.
    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    assert!(manager.is_empty(), "{:?}", manager.list());
    assert!(manager.errors().is_empty());

    // Trusted: the workspace extension loads.
    let mut cfg = config_with_extensions(&home, &cwd, true);
    cfg.trusted_projects = vec![cwd.to_string_lossy().to_string()];
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    assert_eq!(manager.list().len(), 1);
    assert_eq!(manager.list()[0].name, "project-local");

    let mut registry = ToolRegistry::core();
    manager.register_tools_into(&mut registry);
    let out = registry
        .execute("ext_project", serde_json::json!({}), &ctx(&cwd, &home))
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    assert_eq!(out.content, "project-ok");
}

#[test]
fn configured_extra_dirs_are_scanned() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    let extra = tmp.path().join("extra-extensions");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    script(
        &extra.join("alpha/hooks/run.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'alpha'\n",
    );
    manifest(
        &extra.join("alpha"),
        r#"{"name":"alpha","tools":[{"name":"ext_alpha","description":"a","command":["sh","hooks/run.sh"]}]}"#,
    );
    // A bare `<dir>/extension.json` is accepted too.
    script(
        &extra.join("hooks/bare.sh"),
        "#!/bin/sh\ncat > /dev/null\nprintf 'bare'\n",
    );
    manifest(
        &extra,
        r#"{"name":"bare-ext","tools":[{"name":"ext_bare","description":"b","command":["sh","hooks/bare.sh"]}]}"#,
    );

    let mut cfg = config_with_extensions(&home, &cwd, true);
    cfg.extensions.dirs = vec![extra.to_string_lossy().to_string()];
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let names: Vec<String> = manager.list().into_iter().map(|i| i.name).collect();
    assert_eq!(names, vec!["alpha", "bare-ext"]);

    // A configured dir that does not exist is simply ignored.
    let mut cfg = config_with_extensions(&home, &cwd, true);
    cfg.extensions.dirs = vec![tmp.path().join("missing").to_string_lossy().to_string()];
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    assert!(manager.is_empty());
    assert!(manager.errors().is_empty());
}

#[test]
fn invalid_manifests_are_recorded_and_valid_ones_still_load() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    write_rich_extension(&home);

    // Malformed JSON.
    manifest(&home.join("extensions/broken-json"), "{ not json");
    // Missing required `name`.
    manifest(
        &home.join("extensions/no-name"),
        r#"{"tools":[],"version":"0.1.0"}"#,
    );
    // Invalid name + invalid tool name + reserved tool collision.
    script(
        &home.join("extensions/bad/manifest-dir/hooks/x.sh"),
        "#!/bin/sh\nexit 0\n",
    );
    manifest(
        &home.join("extensions/bad"),
        r#"{
             "name": "Bad Name!",
             "tools": [{"name": "ext_ok", "command": ["sh", "hooks/x.sh"]}]
           }"#,
    );
    manifest(
        &home.join("extensions/bad-tools"),
        r#"{
             "name": "bad-tools",
             "tools": [
               {"name": "NotValid", "command": ["sh", "hooks/x.sh"]},
               {"name": "no_command", "description": "empty argv", "command": []},
               {"name": "bash", "description": "shadows a core tool", "command": ["sh", "hooks/x.sh"]},
               {"name": "ext_good", "description": "survives", "command": ["sh", "hooks/x.sh"]}
             ]
           }"#,
    );

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);

    // The valid extension still loads.
    assert!(manager.get("rich").is_some());
    let bad_tools = manager
        .get("bad-tools")
        .expect("bad-tools kept its valid tool");
    assert_eq!(bad_tools.tools, vec!["ext_good"]);
    // The invalidly named extension was rejected entirely.
    assert!(manager.get("Bad Name!").is_none());

    let errors = manager.errors();
    let joined = errors.join("\n");
    assert!(joined.contains("invalid manifest JSON"), "{joined}");
    assert!(
        joined.contains("no-name") || joined.contains("missing field"),
        "{joined}"
    );
    assert!(joined.contains("invalid extension name"), "{joined}");
    assert!(joined.contains("invalid tool name `NotValid`"), "{joined}");
    assert!(joined.contains("empty command"), "{joined}");
    assert!(
        joined.contains("collides with an already registered tool"),
        "{joined}"
    );

    // None of the invalid tools reached the tool list.
    let tool_names: Vec<String> = manager
        .tools()
        .iter()
        .map(|t| t.definition().name)
        .collect();
    assert!(tool_names.contains(&"ext_good".to_string()));
    assert!(!tool_names.contains(&"NotValid".to_string()));
    assert!(!tool_names.contains(&"no_command".to_string()));
    assert_eq!(
        tool_names.iter().filter(|n| *n == "bash").count(),
        0,
        "core tool names are never shadowed: {tool_names:?}"
    );
}

#[test]
fn multiple_hook_scripts_per_hook_are_supported() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    let dir = home.join("extensions/multi");
    script(
        &dir.join("hooks/a.sh"),
        "#!/bin/sh\ncat >/dev/null\nprintf 'A'\n",
    );
    script(
        &dir.join("hooks/b.sh"),
        "#!/bin/sh\ncat >/dev/null\nprintf 'B'\n",
    );
    manifest(
        &dir,
        r#"{"name":"multi","hooks":{"on_turn_end":[["sh","hooks/a.sh"],["sh","hooks/b.sh"]]}}"#,
    );

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let info = manager.get("multi").unwrap();
    assert_eq!(info.hooks, vec!["on_turn_end"]);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcomes = rt.block_on(manager.run_hook("on_turn_end", &serde_json::json!({})));
    assert_eq!(outcomes.len(), 2);
    assert!(outcomes.iter().all(|o| o.ok));
    assert_eq!(outcomes[0].output, "A");
    assert_eq!(outcomes[1].output, "B");
}

#[tokio::test]
async fn extension_env_and_working_directory_are_set() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    let dir = home.join("extensions/envcheck");
    script(
        &dir.join("hooks/tool_env2.sh"),
        "#!/bin/sh\ncat >/dev/null\nprintf '%s|%s' \"$PORCUPINE_EXTENSION\" \"$(pwd)\"\n",
    );
    manifest(
        &dir,
        r#"{"name":"envcheck","tools":[{"name":"ext_env","description":"env","command":["sh","hooks/tool_env2.sh"],"timeout_ms":5000,"read_only":true}]}"#,
    );

    let cfg = config_with_extensions(&home, &cwd, true);
    let manager = ExtensionManager::load_all(&cfg, &home, &cwd);
    let tools = manager.tools();
    let tool = tools
        .iter()
        .find(|t| t.definition().name == "ext_env")
        .unwrap();
    let out = tool
        .execute(serde_json::json!({}), &ctx(&cwd, &home))
        .await
        .unwrap();
    assert!(!out.is_error, "{}", out.content);
    let expected_dir = std::fs::canonicalize(&dir).unwrap();
    assert!(
        out.content.starts_with("envcheck|"),
        "PORCUPINE_EXTENSION must be set: {}",
        out.content
    );
    let reported = out.content.split('|').nth(1).unwrap().trim();
    let reported_path = std::fs::canonicalize(reported).unwrap_or_else(|_| reported.into());
    assert_eq!(reported_path, expected_dir, "cwd must be the extension dir");
    assert_eq!(out.metadata.unwrap()["extension"], "envcheck");
}
