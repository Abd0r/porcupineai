//! Integration tests for the stack crafting helpers used by `/extract-stack`
//! and `/craft-stack`.

use porcupine_core::{ContentBlock, Message};
use porcupine_tools::stacks::{
    craft_stack, extract_stack, find_stack, list_stacks, stack_path, validate_stack_name,
    STACKS_DIR, STACK_FILE_NAME,
};

/// user prompt -> bash tool call -> assistant summary, the shape of a real turn.
fn synthetic_session() -> Vec<Message> {
    let user = Message::user("Fix the failing cargo test in the parser crate");
    let assistant_call = Message::assistant(vec![ContentBlock::tool_call(
        "call-1",
        "bash",
        serde_json::json!({"command": "cargo test -p porcupine-core"}),
    )]);
    let tool_result = Message::new(
        porcupine_core::Role::Tool,
        vec![ContentBlock::tool_result(
            "call-1",
            Some("bash".to_string()),
            "test result: ok. 12 passed; 0 failed",
            false,
        )],
    );
    let edit_call = Message::assistant(vec![ContentBlock::tool_call(
        "call-2",
        "edit",
        serde_json::json!({"path": "crates/porcupine-core/src/config.rs", "old_text": "a", "new_text": "b"}),
    )]);
    let summary =
        Message::assistant_text("Fixed the off-by-one in the config parser and re-ran the tests.");
    vec![user, assistant_call, tool_result, edit_call, summary]
}

#[test]
fn extract_stack_writes_frontmatter_steps_and_summary() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let path = extract_stack(&home, "fix-flaky-test", &cwd, &synthetic_session()).unwrap();
    assert_eq!(
        path,
        home.join(STACKS_DIR)
            .join("fix-flaky-test")
            .join(STACK_FILE_NAME)
    );
    assert!(path.is_file());

    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\n"), "{text}");
    assert!(text.contains("\nname: fix-flaky-test\n"), "{text}");
    assert!(
        text.contains("description: Fix the failing cargo test in the parser crate"),
        "{text}"
    );
    assert!(text.contains("\n---\n# Fix Flaky Test\n"), "{text}");
    assert!(text.contains("## Steps"), "{text}");
    // The observed shell command is carried into the steps verbatim.
    assert!(
        text.contains("Run `cargo test -p porcupine-core`"),
        "steps must mention the observed command: {text}"
    );
    // The observed file edit is carried in too.
    assert!(
        text.contains("crates/porcupine-core/src/config.rs"),
        "steps must mention the edited file: {text}"
    );
    // Verification picks up the test command.
    assert!(text.contains("## Verification"), "{text}");
    assert!(
        text.contains("Run `cargo test -p porcupine-core` and confirm it succeeds"),
        "{text}"
    );
    // Assistant summary becomes the overview.
    assert!(text.contains("## Overview"), "{text}");
    assert!(
        text.contains("Fixed the off-by-one in the config parser"),
        "{text}"
    );
    // No AGENTS.md in cwd -> no fabricated Conventions section.
    assert!(!text.contains("## Conventions"), "{text}");
}

#[test]
fn extract_stack_feeds_conventions_from_agents_md() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::write(
        cwd.join("AGENTS.md"),
        "# Agent notes\n\n- Always run cargo fmt before committing\n- Never edit generated files under target/\n* Keep commits small\n",
    )
    .unwrap();

    let path = extract_stack(&home, "house-rules", &cwd, &synthetic_session()).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("## Conventions"), "{text}");
    assert!(
        text.contains("- Always run cargo fmt before committing"),
        "{text}"
    );
    assert!(
        text.contains("- Never edit generated files under target/"),
        "{text}"
    );
    assert!(text.contains("- Keep commits small"), "{text}");
    // Bullets are trimmed of the `#` heading.
    assert!(!text.contains("- Agent notes"), "{text}");
}

#[test]
fn extract_stack_on_empty_session_still_writes_a_useful_template() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let path = extract_stack(&home, "empty", &cwd, &[]).unwrap();
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\nname: empty\n"), "{text}");
    assert!(text.contains("## Steps"), "{text}");
    assert!(
        text.contains(&format!(
            "Inspect the relevant files under `{}`",
            cwd.display()
        )),
        "{text}"
    );
    assert!(text.contains("## Verification"), "{text}");
    assert!(text.contains("## Notes"), "{text}");
    assert!(
        text.contains("empty session"),
        "must be honest about having no evidence: {text}"
    );
}

#[test]
fn extract_stack_overwrites_previous_extraction() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let first = extract_stack(&home, "repeat", &cwd, &[]).unwrap();
    let first_text = std::fs::read_to_string(&first).unwrap();
    assert!(first_text.contains("empty session"));

    let second = extract_stack(&home, "repeat", &cwd, &synthetic_session()).unwrap();
    assert_eq!(first, second);
    let second_text = std::fs::read_to_string(&second).unwrap();
    assert!(second_text.contains("cargo test -p porcupine-core"));
    assert!(!second_text.contains("empty session"));
}

#[test]
fn craft_stack_scaffolds_valid_frontmatter_and_sections() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let path = craft_stack(&home, "ship-release", "cut a release and publish it", &cwd).unwrap();
    assert_eq!(
        path,
        home.join(STACKS_DIR)
            .join("ship-release")
            .join(STACK_FILE_NAME)
    );
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.starts_with("---\n"), "{text}");
    assert!(text.contains("name: ship-release"), "{text}");
    assert!(
        text.contains("description: cut a release and publish it"),
        "{text}"
    );
    assert!(text.contains("# Ship Release"), "{text}");
    assert!(text.contains("## Overview"), "{text}");
    assert!(text.contains("cut a release and publish it"), "{text}");
    assert!(text.contains("## When to use"), "{text}");
    assert!(text.contains("## Steps"), "{text}");
    assert!(text.contains("## Verification"), "{text}");
    assert!(text.contains("## Pitfalls"), "{text}");
    // Names are normalized (case folded); kebab-case becomes a display title.
    assert!(text.contains("\nname: ship-release\n"), "{text}");
    // Steps are numbered and mention the workspace.
    assert!(
        text.contains("1. Inspect the relevant files under `"),
        "{text}"
    );
    assert!(text.contains(&cwd.display().to_string()), "{text}");
    let step_count = text
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("1. ") || t.starts_with("2. ") || t.starts_with("3. ")
        })
        .count();
    assert!(
        step_count >= 3,
        "expected a handful of starter steps: {text}"
    );
}

#[test]
fn craft_stack_refuses_to_overwrite_an_existing_stack() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let path = craft_stack(&home, "deploy", "ship it", &cwd).unwrap();
    let original = std::fs::read_to_string(&path).unwrap();

    let err = craft_stack(&home, "deploy", "a different goal", &cwd).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("already exists"), "{msg}");
    assert!(msg.contains("edit"), "{msg}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "the existing stack must be untouched"
    );
}

#[test]
fn craft_stack_rejects_empty_goal_and_invalid_names() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    let empty_goal = craft_stack(&home, "valid-name", "   ", &cwd).unwrap_err();
    assert!(empty_goal.to_string().contains("goal must not be empty"));

    for bad in ["../evil", "bad name", "", "-nope"] {
        assert!(
            craft_stack(&home, bad, "goal", &cwd).is_err(),
            "should reject `{bad}`"
        );
    }
    // Nothing was created for the rejected calls.
    assert!(list_stacks(&home).is_empty());
}

#[test]
fn list_stacks_returns_sorted_stack_infos() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let cwd = tmp.path().join("ws");
    std::fs::create_dir_all(&cwd).unwrap();

    // No stacks dir yet -> empty, no error.
    assert!(list_stacks(&home).is_empty());

    craft_stack(&home, "zeta", "last alphabetically", &cwd).unwrap();
    craft_stack(&home, "alpha", "first alphabetically", &cwd).unwrap();
    extract_stack(&home, "middle", &cwd, &synthetic_session()).unwrap();

    let stacks = list_stacks(&home);
    let names: Vec<&str> = stacks.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "middle", "zeta"], "{names:?}");
    let alpha = stacks.iter().find(|s| s.name == "alpha").unwrap();
    assert_eq!(alpha.description, "first alphabetically");
    assert_eq!(
        alpha.path,
        home.join(STACKS_DIR).join("alpha").join(STACK_FILE_NAME)
    );

    // find_stack resolves a single entry and is empty for misses.
    assert_eq!(find_stack(&home, "zeta").unwrap().name, "zeta");
    assert!(find_stack(&home, "nope").is_none());

    // A directory without a SKILL.md is skipped.
    std::fs::create_dir_all(home.join(STACKS_DIR).join("incomplete")).unwrap();
    assert_eq!(list_stacks(&home).len(), 3);
}

#[test]
fn stack_path_validates_the_name() {
    let home = std::path::Path::new("/tmp/state");
    assert_eq!(
        stack_path(home, "Deploy").unwrap(),
        home.join(STACKS_DIR).join("deploy").join(STACK_FILE_NAME)
    );
    assert!(stack_path(home, "../x").is_err());
    assert_eq!(validate_stack_name("ok-name").unwrap(), "ok-name");
}
