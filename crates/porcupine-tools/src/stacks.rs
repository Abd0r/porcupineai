//! Stack crafting helpers for `/extract-stack` and `/craft-stack`.
//!
//! A *stack* is a reusable, on-disk playbook stored as a `SKILL.md` document
//! with YAML frontmatter:
//!
//! ```text
//! <home_dir>/stacks/<name>/SKILL.md
//! ```
//!
//! The layout mirrors the skill discovery layout used by [`crate::capability`]
//! (`<home_dir>/skills/<name>/SKILL.md`), so the same frontmatter parser reads
//! both and the stacks directory can be surfaced anywhere skills are listed.
//!
//! Two writers are provided:
//!
//! * [`extract_stack`] — *deterministic* distillation of what actually
//!   happened in the current session (shell commands and file edits observed in
//!   the transcript, conventions from a workspace `AGENTS.md`, plus the
//!   verification commands that ran). No model is called; nothing is invented.
//!   Sections with no supporting evidence are omitted and a note says so.
//! * [`craft_stack`] — scaffolds a *starter* stack for a goal that has not been
//!   executed yet. It never overwrites an existing stack: creating a stack
//!   twice is an error that tells the caller to edit the file by hand.
//!
//! Names are validated by [`validate_stack_name`]: lowercase
//! `[a-z0-9][a-z0-9-]*`, at most 48 characters, no path separators.

use crate::capability::parse_disk_skill;
use crate::util::{atomic_write, truncate_chars};
use porcupine_core::{ContentBlock, Message, PorcupineError, Result, Role};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Directory under the state dir holding stacks.
pub const STACKS_DIR: &str = "stacks";
/// File name of a stack document.
pub const STACK_FILE_NAME: &str = "SKILL.md";
/// Maximum length of a stack name.
pub const MAX_STACK_NAME_LEN: usize = 48;
/// Maximum number of extracted steps.
pub const MAX_STEPS: usize = 8;
/// Maximum number of extracted conventions bullets.
pub const MAX_CONVENTIONS: usize = 6;
/// Maximum number of extracted verification bullets.
pub const MAX_VERIFICATION: usize = 4;

/// One stack discovered under `<home_dir>/stacks/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StackInfo {
    /// Stack name (directory name; `name:` from the frontmatter when present).
    pub name: String,
    /// One-line description from the frontmatter (or the first heading).
    pub description: String,
    /// Path of the `SKILL.md` file.
    pub path: PathBuf,
}

/// Validate and normalize a stack name.
///
/// Accepts `[a-z0-9][a-z0-9-]*` up to [`MAX_STACK_NAME_LEN`] characters,
/// lowercasing ASCII uppercase input so `/extract-stack Deploy` works. Path
/// separators, dots, spaces and empty input are rejected.
pub fn validate_stack_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(PorcupineError::tool_args(
            "stack",
            "stack name must not be empty",
        ));
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err(PorcupineError::tool_args(
            "stack",
            format!("invalid stack name `{name}`: path separators and `..` are not allowed"),
        ));
    }
    let normalized = trimmed.to_ascii_lowercase();
    if normalized.len() > MAX_STACK_NAME_LEN {
        return Err(PorcupineError::tool_args(
            "stack",
            format!("invalid stack name `{name}`: longer than {MAX_STACK_NAME_LEN} characters"),
        ));
    }
    let mut chars = normalized.chars();
    let Some(first) = chars.next() else {
        return Err(PorcupineError::tool_args(
            "stack",
            "stack name must not be empty",
        ));
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return Err(PorcupineError::tool_args(
            "stack",
            format!("invalid stack name `{name}`: must start with [a-z0-9]"),
        ));
    }
    if let Some(bad) = normalized
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-'))
    {
        return Err(PorcupineError::tool_args(
            "stack",
            format!(
                "invalid stack name `{name}`: character `{bad}` is not allowed (use [a-z0-9-])"
            ),
        ));
    }
    Ok(normalized)
}

/// Path of `<home_dir>/stacks/<name>/SKILL.md` for a validated name.
pub fn stack_path(home_dir: &Path, name: &str) -> Result<PathBuf> {
    let name = validate_stack_name(name)?;
    Ok(home_dir.join(STACKS_DIR).join(name).join(STACK_FILE_NAME))
}

/// List every stack under `<home_dir>/stacks`, sorted by name.
///
/// A directory without a readable `SKILL.md` is skipped. Frontmatter
/// `name`/`description` are read with the same parser the skill scanner uses;
/// when absent, the directory name and the first heading are used.
pub fn list_stacks(home_dir: &Path) -> Vec<StackInfo> {
    let root = home_dir.join(STACKS_DIR);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let file = dir.join(STACK_FILE_NAME);
        let Ok(raw) = std::fs::read_to_string(&file) else {
            continue;
        };
        let parsed = parse_disk_skill(&raw, &file);
        let name = if parsed.name.trim().is_empty() {
            dir.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default()
        } else {
            parsed.name.trim().to_string()
        };
        out.push(StackInfo {
            name,
            description: parsed.description.trim().to_string(),
            path: file,
        });
    }
    out.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    out
}

/// Look up a single stack by name.
pub fn find_stack(home_dir: &Path, name: &str) -> Option<StackInfo> {
    let wanted = validate_stack_name(name).ok()?;
    list_stacks(home_dir).into_iter().find(|s| s.name == wanted)
}

// ---------------------------------------------------------------------------
// Evidence gathering
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct SessionEvidence {
    /// First user prompt (the goal of the session).
    goal: Option<String>,
    /// Distinct shell commands, in execution order.
    commands: Vec<String>,
    /// Distinct file paths touched by read/write/edit tool calls, in order.
    files: Vec<String>,
    /// Distinct verification commands (tests, builds, lints).
    verifications: Vec<String>,
    /// Distinct tool names used, in order of first use.
    tools: Vec<String>,
    /// Distinct failure notes (from error tool results).
    failures: Vec<String>,
    /// Assistant's final text summary.
    summary: Option<String>,
    /// Total number of messages inspected.
    message_count: usize,
}

fn gather_evidence(messages: &[Message]) -> SessionEvidence {
    let mut ev = SessionEvidence {
        message_count: messages.len(),
        ..SessionEvidence::default()
    };
    let mut seen_commands: BTreeSet<String> = BTreeSet::new();
    let mut seen_files: BTreeSet<String> = BTreeSet::new();
    let mut seen_tools: BTreeSet<String> = BTreeSet::new();
    let mut seen_failures: BTreeSet<String> = BTreeSet::new();

    for message in messages {
        match message.role {
            Role::User => {
                if ev.goal.is_none() {
                    let text = message.text();
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        ev.goal = Some(first_line(trimmed, 160));
                    }
                }
            }
            Role::Assistant => {
                let text = message.text();
                if !text.trim().is_empty() {
                    ev.summary = Some(first_line(text.trim(), 200));
                }
                for (_id, name, args) in message.tool_calls() {
                    if seen_tools.insert(name.to_string()) {
                        ev.tools.push(name.to_string());
                    }
                    match name {
                        "bash" | "shell" | "run" | "exec" => {
                            let command = args
                                .get("command")
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(command) = command {
                                maybe_push_command(&mut ev, &mut seen_commands, command);
                            }
                        }
                        _ => {
                            let path = args
                                .get("path")
                                .or_else(|| args.get("file"))
                                .and_then(|v| v.as_str())
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            if let Some(path) = path {
                                if seen_files.insert(path.to_string()) {
                                    ev.files.push(path.to_string());
                                }
                            }
                        }
                    }
                }
            }
            Role::Tool => {
                for block in &message.content {
                    if let ContentBlock::ToolResult {
                        tool_name,
                        content,
                        is_error,
                        ..
                    } = block
                    {
                        if *is_error && ev.failures.len() < MAX_VERIFICATION {
                            let note = first_line(content.trim(), 120);
                            if !note.is_empty() && seen_failures.insert(note.clone()) {
                                ev.failures.push(note);
                            }
                        }
                        let _ = tool_name;
                    }
                }
            }
            Role::System => {}
        }
    }
    ev
}

/// Record a shell command and, when it looks like verification, mirror it into
/// the verification bucket.
fn maybe_push_command(ev: &mut SessionEvidence, seen: &mut BTreeSet<String>, command: &str) {
    let command = collapse_whitespace(command);
    if command.is_empty() {
        return;
    }
    let recorded = seen.insert(command.clone());
    if recorded && ev.commands.len() < MAX_STEPS {
        ev.commands.push(command.clone());
    }
    if is_verification_command(&command) && ev.verifications.len() < MAX_VERIFICATION {
        ev.verifications.push(command);
    }
}

/// True when a command looks like a test, build, lint or type-check run.
fn is_verification_command(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "cargo test",
        "cargo check",
        "cargo clippy",
        "cargo build",
        "cargo fmt",
        "npm test",
        "npm run",
        "pnpm test",
        "pnpm ",
        "yarn test",
        "pytest",
        "python -m pytest",
        "go test",
        "go build",
        "make test",
        "make check",
        "jest",
        "vitest",
        "ruff",
        "mypy",
        "tsc",
        "bun test",
        "rspec",
        "bats",
    ];
    MARKERS.iter().any(|m| lower.contains(m))
}

/// Read the first few bullet lines from the workspace `AGENTS.md`, when one
/// exists. Returns an empty list when there is no such file.
fn workspace_conventions(cwd: &Path) -> Vec<String> {
    let candidates = [
        cwd.join("AGENTS.md"),
        cwd.join(".porcupine").join("AGENTS.md"),
    ];
    for candidate in candidates {
        let Ok(raw) = std::fs::read_to_string(&candidate) else {
            continue;
        };
        let mut bullets: Vec<String> = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            let bullet = trimmed
                .strip_prefix("- ")
                .or_else(|| trimmed.strip_prefix("* "))
                .or_else(|| trimmed.strip_prefix("+ "));
            let Some(text) = bullet else {
                continue;
            };
            let text = collapse_whitespace(text);
            if text.is_empty() {
                continue;
            }
            bullets.push(truncate_chars(&text, 160));
            if bullets.len() >= MAX_CONVENTIONS {
                break;
            }
        }
        if !bullets.is_empty() {
            return bullets;
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Skill documents
// ---------------------------------------------------------------------------

/// Heading + body of a stack document, rendered into `SKILL.md`.
struct StackDoc {
    name: String,
    description: String,
    title: String,
    when_to_use: Vec<String>,
    steps: Vec<String>,
    conventions: Vec<String>,
    verification: Vec<String>,
    pitfalls: Vec<String>,
    notes: Vec<String>,
    overview: Option<String>,
}

impl StackDoc {
    fn render(&self) -> String {
        let mut out = String::new();
        out.push_str("---\n");
        out.push_str(&format!("name: {}\n", self.name));
        out.push_str(&format!(
            "description: {}\n",
            quote_frontmatter(&self.description)
        ));
        out.push_str("---\n");
        out.push_str(&format!("# {}\n", self.title));
        if let Some(overview) = &self.overview {
            out.push_str("\n## Overview\n");
            out.push_str(&format!("{}\n", overview.trim()));
        }
        if !self.when_to_use.is_empty() {
            out.push_str("\n## When to use\n");
            for item in &self.when_to_use {
                out.push_str(&format!("- {}\n", item));
            }
        }
        out.push_str("\n## Steps\n");
        if self.steps.is_empty() {
            out.push_str("1. Fill in the steps for this stack.\n");
        } else {
            for (i, step) in self.steps.iter().enumerate() {
                out.push_str(&format!("{}. {}\n", i + 1, step));
            }
        }
        if !self.conventions.is_empty() {
            out.push_str("\n## Conventions\n");
            for item in &self.conventions {
                out.push_str(&format!("- {}\n", item));
            }
        }
        if !self.verification.is_empty() {
            out.push_str("\n## Verification\n");
            for item in &self.verification {
                out.push_str(&format!("- {}\n", item));
            }
        }
        if !self.pitfalls.is_empty() {
            out.push_str("\n## Pitfalls\n");
            for item in &self.pitfalls {
                out.push_str(&format!("- {}\n", item));
            }
        }
        if !self.notes.is_empty() {
            out.push_str("\n## Notes\n");
            for item in &self.notes {
                out.push_str(&format!("- {}\n", item));
            }
        }
        out
    }
}

/// Distill the current session/workspace into `<home_dir>/stacks/<name>/SKILL.md`.
///
/// The extraction is deterministic: steps come from the shell commands and file
/// edits observed in `messages`, conventions come from a workspace `AGENTS.md`
/// when one is present, and verification lines come from commands that look
/// like test/build/lint runs. Sections with no evidence are omitted rather than
/// fabricated; an empty session still produces a minimal template that says so.
pub fn extract_stack(
    home_dir: &Path,
    name: &str,
    cwd: &Path,
    messages: &[Message],
) -> Result<PathBuf> {
    let name = validate_stack_name(name)?;
    let ev = gather_evidence(messages);
    let conventions = workspace_conventions(cwd);

    let mut notes: Vec<String> = Vec::new();
    let mut steps: Vec<String> = Vec::new();
    for command in &ev.commands {
        steps.push(format!("Run `{}`", escape_for_step(command)));
    }
    for path in ev.files.iter().take(MAX_STEPS.saturating_sub(steps.len())) {
        steps.push(format!("Inspect or edit `{}`", escape_for_step(path)));
    }
    if steps.is_empty() {
        notes.push(
            "Extracted from an empty session: no commands or file edits were recorded, so the steps and verification below are a starting template rather than observed practice."
                .to_string(),
        );
        let cwd_label = cwd.display().to_string();
        steps.push(format!(
            "Inspect the relevant files under `{}`",
            escape_for_step(&cwd_label)
        ));
        steps.push("Apply the change in small, reviewable steps".to_string());
        steps.push("Verify the result with the project's checks".to_string());
    }

    let when_to_use = {
        let mut lines = Vec::new();
        match &ev.goal {
            Some(goal) => lines.push(format!("When the task matches: {}", trim_sentence(goal))),
            None => lines.push(format!(
                "When a task in `{}` matches this stack's purpose",
                cwd.display()
            )),
        }
        if !ev.tools.is_empty() {
            lines.push(format!(
                "Tools this session used: {}",
                ev.tools
                    .iter()
                    .take(8)
                    .map(|t| format!("`{t}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        lines
    };

    let verification = if ev.verifications.is_empty() {
        if steps.is_empty() {
            Vec::new()
        } else {
            vec![
                "Run the project's tests and checks and confirm they pass".to_string(),
                "Re-read the original request and confirm each part is covered".to_string(),
            ]
        }
    } else {
        ev.verifications
            .iter()
            .map(|c| format!("Run `{}` and confirm it succeeds", escape_for_step(c)))
            .collect()
    };

    let mut pitfalls: Vec<String> = Vec::new();
    for failure in &ev.failures {
        pitfalls.push(format!("Observed failure: {}", trim_sentence(failure)));
    }

    if ev.message_count == 0 {
        notes.push(
            "No messages were available, so the description and steps are placeholders derived from the workspace path."
                .to_string(),
        );
    }

    let description = match &ev.goal {
        Some(goal) => trim_sentence(goal),
        None => format!("Distilled stack for workflows in {}", cwd.display()),
    };

    let doc = StackDoc {
        name: name.clone(),
        description: truncate_chars(&collapse_whitespace(&description), 180),
        title: title_from_name(&name),
        when_to_use,
        steps,
        conventions,
        verification,
        pitfalls,
        notes,
        overview: ev.summary.as_ref().map(|s| trim_sentence(s)),
    };

    let path = home_dir.join(STACKS_DIR).join(&name).join(STACK_FILE_NAME);
    atomic_write(&path, doc.render().as_bytes(), true)?;
    Ok(path)
}

/// Scaffold a starter stack for `goal` at `<home_dir>/stacks/<name>/SKILL.md`.
///
/// Errors when a stack with that name already exists — overwriting an existing
/// stack is a manual operation (`write`/`edit` the `SKILL.md` yourself) so a
/// typo in a name can never clobber curated instructions.
pub fn craft_stack(home_dir: &Path, name: &str, goal: &str, cwd: &Path) -> Result<PathBuf> {
    let name = validate_stack_name(name)?;
    let goal_line = collapse_whitespace(goal);
    if goal_line.is_empty() {
        return Err(PorcupineError::tool_args(
            "stack",
            "goal must not be empty (describe what the stack is for)",
        ));
    }
    let path = home_dir.join(STACKS_DIR).join(&name).join(STACK_FILE_NAME);
    if path.exists() {
        return Err(PorcupineError::tool_args(
            "stack",
            format!(
                "stack `{name}` already exists at {}: edit that SKILL.md directly to change it, \
                 or pick another name (craft never overwrites a stack)",
                path.display()
            ),
        ));
    }

    let cwd_label = escape_for_step(&cwd.display().to_string());
    let goal_summary = trim_sentence(&goal_line);

    let conventions = workspace_conventions(cwd);
    let mut when_to_use = vec![format!("When the task matches: {}", goal_summary)];
    when_to_use.push(
        "When you want a repeatable sequence instead of improvising the steps again".to_string(),
    );

    let steps = vec![
        format!("Inspect the relevant files under `{cwd_label}` before changing anything"),
        format!("Plan the change: write down what `{}` requires and how to verify it", escape_for_step(&goal_summary)),
        "Implement the change in small, reviewable steps".to_string(),
        format!(
            "Verify with the project's tests and checks (for example the command you would run under `{cwd_label}`)"
        ),
        "Review the diff for correctness, error handling and missing coverage".to_string(),
    ];

    let verification = vec![
        "Run the project's test suite and confirm it passes".to_string(),
        "Run the type checker / linter and confirm it reports no new problems".to_string(),
        "Re-check the original request line by line against what changed".to_string(),
    ];

    let pitfalls = vec![
        "Do not claim success without running the verification commands".to_string(),
        "Do not edit unrelated files while applying this stack".to_string(),
        format!(
            "Double-check anything assuming paths under `{cwd_label}`; move the stack if the project layout differs"
        ),
    ];

    let doc = StackDoc {
        name: name.clone(),
        description: truncate_chars(&goal_line, 180),
        title: title_from_name(&name),
        when_to_use,
        steps,
        conventions,
        verification,
        pitfalls,
        notes: vec![
            format!("Scaffolded by `/craft-stack` for: {goal_summary}"),
            "This is a starter template: replace the generic steps with the concrete commands that worked."
                .to_string(),
        ],
        overview: Some(goal_summary),
    };

    atomic_write(&path, doc.render().as_bytes(), true)?;
    Ok(path)
}

// ---------------------------------------------------------------------------
// Small text helpers
// ---------------------------------------------------------------------------

fn title_from_name(name: &str) -> String {
    let mut out = String::new();
    let mut capitalize = true;
    for ch in name.chars() {
        if ch == '-' || ch == '_' {
            out.push(' ');
            capitalize = true;
            continue;
        }
        if capitalize {
            out.extend(ch.to_uppercase());
            capitalize = false;
        } else {
            out.push(ch);
        }
    }
    out
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_line(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    collapse_whitespace(line).chars().take(max_chars).collect()
}

fn trim_sentence(text: &str) -> String {
    let cleaned = collapse_whitespace(text);
    let trimmed = cleaned.trim_end_matches(['.', ',', ';']).to_string();
    if trimmed.is_empty() {
        cleaned
    } else {
        trimmed
    }
}

/// Escape text that would break an inline markdown code span.
fn escape_for_step(text: &str) -> String {
    text.replace('`', "'").replace(['\n', '\r'], " ")
}

/// Frontmatter values are single-line; quote only when the value needs it.
fn quote_frontmatter(value: &str) -> String {
    let single_line = collapse_whitespace(value);
    let needs_quotes = single_line.contains(':')
        || single_line.starts_with('-')
        || single_line.starts_with('#')
        || single_line.contains('"');
    if needs_quotes {
        format!("\"{}\"", single_line.replace('"', "'"))
    } else {
        single_line
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_stack_name_accepts_and_normalizes() {
        assert_eq!(validate_stack_name("deploy").unwrap(), "deploy");
        assert_eq!(
            validate_stack_name("Deploy-Hotfix").unwrap(),
            "deploy-hotfix"
        );
        assert_eq!(validate_stack_name("  v2-release  ").unwrap(), "v2-release");
    }

    #[test]
    fn validate_stack_name_rejects_bad_input() {
        for bad in [
            "",
            "   ",
            "../escape",
            "a/b",
            "a\\b",
            "-leading",
            "has space",
            "under_score",
            "name.with.dots",
            &"x".repeat(MAX_STACK_NAME_LEN + 1),
        ] {
            assert!(validate_stack_name(bad).is_err(), "should reject `{bad}`");
        }
    }

    #[test]
    fn title_from_name_title_cases() {
        assert_eq!(title_from_name("deploy-hotfix"), "Deploy Hotfix");
        assert_eq!(title_from_name("v2"), "V2");
    }

    #[test]
    fn verification_markers_match_real_commands() {
        assert!(is_verification_command("cargo test -p foo"));
        assert!(is_verification_command("pytest -q"));
        assert!(!is_verification_command("ls -la"));
    }
}
