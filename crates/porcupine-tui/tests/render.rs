//! Rendering tests for the Ember Neon Cockpit HUD.
//!
//! Every test renders `TuiApp` into a `TestBackend` buffer and asserts on the
//! produced text so the HUD chrome, joints, borders, footer and startup screen
//! are pinned by golden strings.

use crossterm::event::KeyCode;
use porcupine_core::{
    AgentEvent, HudMode, InteractionMode, PlanRecord, PlanStepStatus, StreamEvent, SubagentRunInfo,
    SubagentStatus, ThinkingLevel, Usage,
};
use porcupine_tui::draw::{self, format_window, mini_bar};
use porcupine_tui::{TuiApp, TuiOptions};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

const W_BIG: u16 = 120;
const H_BIG: u16 = 30;
const W_SMALL: u16 = 80;
const H_SMALL: u16 = 24;

fn options() -> TuiOptions {
    TuiOptions {
        cwd: std::path::PathBuf::from("/home/dev/porcupine"),
        git_branch: Some("main".to_string()),
        model_label: "claude-fable-5".to_string(),
        thinking_level: ThinkingLevel::Medium,
        mode: InteractionMode::Auto,
        hud_mode: HudMode::Cockpit,
        version: "0.1.0".to_string(),
        startup_summary: "3 providers · 42 models · session s-1 · no plan".to_string(),
    }
}

/// Render at `w`x`h` and return the screen as trimmed text lines.
fn render(app: &TuiApp, w: u16, h: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let mut out = Vec::with_capacity(h as usize);
    for y in 0..h {
        let mut line = String::new();
        for x in 0..w {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push(line.trim_end().to_string());
    }
    out
}

/// Render and keep the untrimmed, fixed-width lines.
fn render_full(app: &TuiApp, w: u16, h: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let mut out = Vec::with_capacity(h as usize);
    for y in 0..h {
        let mut line = String::new();
        for x in 0..w {
            line.push_str(buf[(x, y)].symbol());
        }
        out.push(line);
    }
    out
}

fn joined(app: &TuiApp, w: u16, h: u16) -> String {
    render(app, w, h).join("\n")
}

fn big_plan() -> PlanRecord {
    let mut plan = PlanRecord::new(
        "ship the cockpit",
        "build the ember neon hud",
        &[
            "read the frozen contract".to_string(),
            "write the hud modules".to_string(),
            "run the test suite".to_string(),
            "wire the cli".to_string(),
        ],
    );
    plan.steps[0].status = PlanStepStatus::Done;
    plan.steps[1].status = PlanStepStatus::Active;
    plan
}

fn active_app() -> TuiApp {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::TurnStarted {
        turn_id: "turn-1".to_string(),
        session_id: "session-1".to_string(),
    });
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "Let me read the voices config first.".to_string(),
    }));
    app.set_plan(Some(big_plan()));
    let mut running = SubagentRunInfo::new("run-1", "explorer", "scan the repo", None);
    running.status = SubagentStatus::Running;
    running.last_tool = Some("read".to_string());
    running.phase = "reading".to_string();
    let mut done = SubagentRunInfo::new("run-2", "tester", "run the suite", None);
    done.status = SubagentStatus::Done;
    done.phase = "done".to_string();
    app.set_subagents(vec![running, done]);
    app.set_usage(
        Usage::from_parts(20_000, 1_000, 30_000, 2_000),
        76_800,
        200_000,
        0.0123,
    );
    app
}

fn strip_trailing_ws(lines: &[String]) -> Vec<String> {
    lines.iter().map(|l| l.trim_end().to_string()).collect()
}

// ---------------------------------------------------------------------------
// Golden snapshots
// ---------------------------------------------------------------------------

#[test]
fn golden_startup_snapshot_120x30() {
    let app = TuiApp::new(options());
    let expected = vec![
        " ◈ PORCUPINE                                                          porcupine (main) · AUTO · claude-fable-5 · medium",
        "────────────────────────────────────────────────────────────────────────────────────────┬───────────────────────────────",
        "                                                                                        │",
        "                                                                                        │ ◈ PLAN              0/0 ▱▱▱▱▱",
        "                                                                                        │ no plan yet",
        "                                                                                        │",
        "                                                                                        │ ─────────────────────────────",
        "                                                                                        │",
        "        ██████╗  ██████╗ ██████╗  ██████╗██╗   ██╗██████╗ ██╗███╗   ██╗███████╗         │ ◈ SUBAGENTS               0/3",
        "        ██╔══██╗██╔═══██╗██╔══██╗██╔════╝██║   ██║██╔══██╗██║████╗  ██║██╔════╝         │ no subagents",
        "        ██████╔╝██║   ██║██████╔╝██║     ██║   ██║██████╔╝██║██╔██╗ ██║█████╗           │",
        "        ██╔═══╝ ██║   ██║██╔══██╗██║     ██║   ██║██╔═══╝ ██║██║╚██╗██║██╔══╝           │ ─────────────────────────────",
        "        ██║     ╚██████╔╝██║  ██║╚██████╗╚██████╔╝██║     ██║██║ ╚████║███████╗         │",
        "        ╚═╝      ╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚═╝  ╚═══╝╚══════╝         │ ◈ TASKS                     0",
        "                                                                                        │ no tasks",
        "                              ◈  A G E N T   C O C K P I T                              │",
        "                                                                                        │",
        "                    3 providers · 42 models · session s-1 · no plan                     │",
        "                    /model  ·  /theme  ·  /login  ·  /view  ·  /help                    │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "────────────────────────────────────────────────────────────────────────────────────────┴───────────────────────────────",
        " ▎ Ask anything  ·  /help  ·  @file",
        "────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────",
        " ▱▱▱▱▱▱▱▱▱▱   0.0%/0 · cache 0% · $0.0000                                        ^T thought · ^O tools · ^B hud · /help",
    ];
    let got = render(&app, W_BIG, H_BIG);
    assert_eq!(
        strip_trailing_ws(&got),
        expected,
        "\n--- got ---\n{}",
        got.join("\n")
    );
    assert_eq!(got.len(), expected.len());
}

#[test]
fn golden_startup_snapshot_80x24() {
    let app = TuiApp::new(options());
    let expected = vec![
        " ◈ PORCUPINE                  porcupine (main) · AUTO · claude-fable-5 · medium",
        "────────────────────────────────────────────────────────────────────────────────",
        "",
        "",
        "",
        "    ██████╗  ██████╗ ██████╗  ██████╗██╗   ██╗██████╗ ██╗███╗   ██╗███████╗",
        "    ██╔══██╗██╔═══██╗██╔══██╗██╔════╝██║   ██║██╔══██╗██║████╗  ██║██╔════╝",
        "    ██████╔╝██║   ██║██████╔╝██║     ██║   ██║██████╔╝██║██╔██╗ ██║█████╗",
        "    ██╔═══╝ ██║   ██║██╔══██╗██║     ██║   ██║██╔═══╝ ██║██║╚██╗██║██╔══╝",
        "    ██║     ╚██████╔╝██║  ██║╚██████╗╚██████╔╝██║     ██║██║ ╚████║███████╗",
        "    ╚═╝      ╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚═╝  ╚═══╝╚══════╝",
        "",
        "                          ◈  A G E N T   C O C K P I T",
        "",
        "                3 providers · 42 models · session s-1 · no plan",
        "                /model  ·  /theme  ·  /login  ·  /view  ·  /help",
        "",
        "",
        "",
        "",
        "────────────────────────────────────────────────────────────────────────────────",
        " ▎ Ask anything  ·  /help  ·  @file",
        "────────────────────────────────────────────────────────────────────────────────",
        " ▱▱▱▱▱▱▱▱▱▱   0.0%/0 · cache 0% · $0.0000",
    ];
    let got = render(&app, W_SMALL, H_SMALL);
    assert_eq!(
        strip_trailing_ws(&got),
        expected,
        "\n--- got ---\n{}",
        got.join("\n")
    );
}

#[test]
fn golden_active_snapshot_120x30() {
    let app = active_app();
    let expected = vec![
        " ◈ PORCUPINE                                                          porcupine (main) · AUTO · claude-fable-5 · medium",
        "────────────────────────────────────────────────────────────────────────────────────────┬───────────────────────────────",
        "                                                                                        │",
        "  Let me read the voices config first.                                                  │ ◈ PLAN              1/4 ▰▱▱▱▱",
        "                                                                                        │ ✓ 1. read the frozen contract",
        "                                                                                        │ ▸ 2. write the hud modules",
        "                                                                                        │ ○ 3. run the test suite",
        "                                                                                        │ ○ 4. wire the cli",
        "                                                                                        │",
        "                                                                                        │ ─────────────────────────────",
        "                                                                                        │",
        "                                                                                        │ ◈ SUBAGENTS               1/3",
        "                                                                                        │ ▸ @explorer · read",
        "                                                                                        │ ✓ @tester · done",
        "                                                                                        │",
        "                                                                                        │ ─────────────────────────────",
        "                                                                                        │",
        "                                                                                        │ ◈ TASKS                     0",
        "                                                                                        │ no tasks",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "                                                                                        │",
        "─ ◇ ◈ ◇ Reasoning · esc ────────────────────────────────────────────────────────────────┴───────────────────────────────",
        " ▎ Enter queue follow-up  ·  Tab steer now  ·  Esc cancel",
        "────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────",
        " ▰▰▰▰▱▱▱▱▱▱  38.4%/200k · cache 58% · $0.0123                                    ^T thought · ^O tools · ^B hud · /help",
    ];
    let got = strip_trailing_ws(&render(&app, W_BIG, H_BIG));
    assert_eq!(got, expected, "\n--- got ---\n{}", got.join("\n"));
}

#[test]
fn golden_active_snapshot_80x24() {
    let app = active_app();
    let expected_head = [
        " ◈ PORCUPINE                  porcupine (main) · AUTO · claude-fable-5 · medium",
        "────────────────────────────────────────────────────────────────────────────────",
        "",
        "  Let me read the voices config first.",
    ];
    let got = strip_trailing_ws(&render(&app, W_SMALL, H_SMALL));
    assert_eq!(got[..4], expected_head[..]);
    // The cockpit is gone at 80 columns, so plan + subagent chips move into
    // the footer.
    assert!(got[23].contains("◈ 1/4"), "footer: {}", got[23]);
    assert!(got[23].contains("@explorer"), "footer: {}", got[23]);
    assert!(!got.join("\n").contains("◈ PLAN"));
}

// ---------------------------------------------------------------------------
// Header rail
// ---------------------------------------------------------------------------

#[test]
fn header_rail_contents() {
    let app = TuiApp::new(options());
    let lines = render(&app, W_BIG, H_BIG);
    let head = &lines[0];
    assert!(head.trim_start().starts_with("◈ PORCUPINE"), "head: {head}");
    assert!(!head.contains("READY"), "head: {head}");
    assert!(!head.contains("WORKING"), "head: {head}");
    assert!(head.contains("porcupine (main)"), "head: {head}");
    assert!(head.contains("AUTO"), "head: {head}");
    assert!(head.contains("claude-fable-5 · medium"), "head: {head}");
    // Rule row spans the full width and has the cockpit joint.
    let rule = &lines[1];
    assert!(rule.starts_with('─'));
    assert!(rule.contains('┬'));
    assert_eq!(rule.chars().count(), W_BIG as usize);
}

#[test]
fn header_working_led_ticks() {
    let mut app = TuiApp::new(options());
    assert!(!app.needs_animation_tick());
    app.set_working(true);
    assert!(app.needs_animation_tick());
    let first = app.kinetic_activity().expect("kinetic frame");
    app.tick();
    let second = app.kinetic_activity().expect("kinetic frame 2");
    assert_ne!(
        first.0, second.0,
        "kinetic animation should advance on tick"
    );
    let frame = joined(&app, W_BIG, H_BIG);
    assert!(frame.contains("Reasoning"), "frame: {frame}");
    app.set_working(false);
    assert!(!app.needs_animation_tick());
}

#[test]
fn header_rule_has_no_joint_without_panel() {
    let mut app = TuiApp::new(options());
    app.set_hud_mode(HudMode::Compact);
    let lines = render(&app, W_BIG, H_BIG);
    assert!(
        !lines[1].contains('┬'),
        "rule should be plain: {}",
        lines[1]
    );
    assert_eq!(lines[1].chars().count(), W_BIG as usize);
}

// ---------------------------------------------------------------------------
// Cockpit panel
// ---------------------------------------------------------------------------

#[test]
fn cockpit_visible_at_120_hidden_at_80() {
    let app = active_app();
    let big = joined(&app, W_BIG, H_BIG);
    assert!(big.contains("◈ PLAN"), "plan section missing at 120");
    assert!(
        big.contains("◈ SUBAGENTS"),
        "subagent section missing at 120"
    );
    let small = joined(&app, W_SMALL, H_SMALL);
    assert!(!small.contains("◈ PLAN"), "plan section leaked at 80");
    assert!(!small.contains("◈ SUBAGENTS"), "subagent leaked at 80");
}

#[test]
fn panel_is_exactly_32_columns_with_aligned_joints() {
    let app = active_app();
    let lines = render_full(&app, W_BIG, H_BIG);
    let panel_left = (W_BIG - 32) as usize;
    // The top rule joint marks the panel's left border column.
    let rule: Vec<char> = lines[1].chars().collect();
    assert_eq!(rule[panel_left], '┬', "rule joint misaligned");
    // The editor top hairline carries the ┴ joint at the same column.
    let edit_top = lines
        .iter()
        .position(|l| l.chars().nth(panel_left) == Some('┴'))
        .expect("editor top hairline with joint");
    let panel_rows = edit_top - 2;
    for (row, line) in lines.iter().enumerate().skip(2).take(panel_rows) {
        let chars: Vec<char> = line.chars().collect();
        assert_eq!(chars[panel_left], '│', "panel border missing on row {row}");
    }
    let edit_chars: Vec<char> = lines[edit_top].chars().collect();
    assert_eq!(edit_chars[panel_left], '┴', "editor joint misaligned");
    assert_eq!(edit_chars[0], '─');
    assert_eq!(edit_chars[W_BIG as usize - 1], '─');
    // Right edge of the panel content is the last column of the screen.
    let plan_row = lines
        .iter()
        .find(|l| l.contains("◈ PLAN"))
        .expect("plan header row");
    assert_eq!(plan_row.chars().count(), W_BIG as usize);
}

#[test]
fn editor_borders_are_unbroken() {
    for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL)] {
        // At rest (not working), editor top/bottom hairlines have only rule chars
        // and the body carries the left accent bar `┃` at col 1.
        let mut app = active_app();
        app.set_working(false);
        let lines = render_full(&app, w, h);
        let bottom = h as usize - 2;
        let top = bottom - 2;
        for (idx, ch) in lines[top].chars().enumerate() {
            match ch {
                '─' | '┴' => {}
                other => panic!("unexpected char {other:?} at top hairline col {idx}"),
            }
        }
        for (idx, ch) in lines[bottom].chars().enumerate() {
            match ch {
                '─' => {}
                other => panic!("unexpected char {other:?} at bottom hairline col {idx}"),
            }
        }
        let body: Vec<char> = lines[top + 1].chars().collect();
        assert_eq!(body[1], '▎', "composer left accent bar missing");
    }
}

#[test]
fn panel_shows_only_plan_and_subagents_sections() {
    let app = active_app();
    let lines = render(&app, W_BIG, H_BIG);
    let panel_left = (W_BIG - 32) as usize;
    let mut headers = Vec::new();
    for line in &lines {
        let chars: Vec<char> = line.chars().collect();
        if chars.len() > panel_left && chars[panel_left] == '│' {
            let body: String = chars[panel_left + 1..].iter().collect();
            if body.contains('◈') {
                headers.push(body.trim().to_string());
            }
        }
    }
    assert_eq!(headers.len(), 3, "panel headers: {headers:?}");
    assert!(headers[0].starts_with("◈ PLAN"));
    assert!(headers[1].starts_with("◈ SUBAGENTS"));
    assert!(headers[2].starts_with("◈ TASKS"));
}

#[test]
fn plan_section_renders_counts_bar_and_status_glyphs() {
    let mut plan = PlanRecord::new(
        "ship the cockpit",
        "build the ember neon hud",
        &[
            "pending step".to_string(),
            "active step".to_string(),
            "verifying step".to_string(),
            "done step".to_string(),
            "failed step".to_string(),
            "blocked step".to_string(),
            "cancelled step".to_string(),
            "skipped step".to_string(),
        ],
    );
    plan.steps[0].status = PlanStepStatus::Pending;
    plan.steps[1].status = PlanStepStatus::Active;
    plan.steps[2].status = PlanStepStatus::Verifying;
    plan.steps[3].status = PlanStepStatus::Done;
    plan.steps[4].status = PlanStepStatus::Failed;
    plan.steps[5].status = PlanStepStatus::Blocked;
    plan.steps[6].status = PlanStepStatus::Cancelled;
    plan.steps[7].status = PlanStepStatus::Skipped;
    let mut app = TuiApp::new(options());
    app.set_plan(Some(plan));
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("1/8"), "counts missing: {text}");
    assert!(text.contains("▰▱▱▱▱"), "progress bar missing");
    for glyph in ALL_STATUSES {
        assert!(
            text.contains(glyph.glyph()),
            "glyph {} for {:?} missing",
            glyph.glyph(),
            glyph
        );
    }
    for label in [
        "1. pending step",
        "2. active step",
        "3. verifying step",
        "4. done step",
        "5. failed step",
        "6. blocked step",
        "7. cancelled step",
        "8. skipped step",
    ] {
        assert!(
            text.lines().any(|l| l.contains(label)),
            "step label missing: {label}"
        );
    }
}

#[test]
fn plan_long_step_text_is_ellipsized_inside_panel() {
    let mut plan = PlanRecord::new(
        "long",
        "long step text",
        &[
            "this is an extremely long plan step that cannot possibly fit inside the narrow cockpit panel column width".to_string(),
        ],
    );
    plan.steps[0].status = PlanStepStatus::Active;
    let mut app = TuiApp::new(options());
    app.set_plan(Some(plan));
    let lines = render_full(&app, W_BIG, H_BIG);
    let row = lines
        .iter()
        .find(|l| l.contains("1. this is"))
        .expect("plan step row");
    assert!(row.contains('…'), "long step should be ellipsized: {row}");
    assert_eq!(row.chars().count(), W_BIG as usize);
}

#[test]
fn plan_section_placeholder_when_none() {
    let app = TuiApp::new(options());
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("no plan yet"));
}

#[test]
fn subagent_rows_render_live_and_update() {
    let mut app = TuiApp::new(options());
    let mut run = SubagentRunInfo::new("run-9", "scout", "look at stuff", None);
    run.status = SubagentStatus::Queued;
    run.phase = "queued".to_string();
    app.handle_agent_event(AgentEvent::SubagentUpdated { run: run.clone() });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("○ @scout · queued"), "queued row: {text}");
    assert!(
        text.contains("▸ 1/3") || text.contains("1/3"),
        "active counter: {text}"
    );

    run.status = SubagentStatus::Running;
    run.last_tool = Some("grep".to_string());
    run.phase = "searching".to_string();
    app.handle_agent_event(AgentEvent::SubagentUpdated { run: run.clone() });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("▸ @scout · grep"), "running row: {text}");
    assert!(text.contains("1/3"), "active counter: {text}");

    app.handle_agent_event(AgentEvent::SubagentsUpdated {
        runs: vec![run.clone()],
    });
    assert_eq!(app.subagents().len(), 1);

    run.status = SubagentStatus::Failed;
    run.error = Some("boom".to_string());
    app.handle_agent_event(AgentEvent::SubagentUpdated { run });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("✗ @scout · grep"), "failed row: {text}");
    assert!(text.contains("0/3"), "active counter after failure: {text}");
}

#[test]
fn subagent_placeholder_when_none() {
    let app = TuiApp::new(options());
    assert!(joined(&app, W_BIG, H_BIG).contains("no subagents"));
}

// ---------------------------------------------------------------------------
// Forbidden tokens
// ---------------------------------------------------------------------------

fn assert_no_forbidden(app: &TuiApp, label: &str) {
    for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL)] {
        let text = joined(app, w, h);
        for line in text.lines() {
            for token in line.split(|c: char| !c.is_ascii_alphanumeric()) {
                assert_ne!(
                    token.to_ascii_uppercase(),
                    "RUST",
                    "found forbidden token in {label} at {w}x{h}: {line}"
                );
            }
            assert!(
                !line.to_uppercase().contains("TELEMETRY"),
                "found TELEMETRY in {label} at {w}x{h}: {line}"
            );
        }
    }
}

#[test]
fn no_forbidden_tokens_in_any_state() {
    let startup = TuiApp::new(options());
    assert_no_forbidden(&startup, "startup");

    let active = active_app();
    assert_no_forbidden(&active, "active");

    let mut minimal = active_app();
    minimal.set_hud_mode(HudMode::Minimal);
    assert_no_forbidden(&minimal, "minimal");

    let mut compact = active_app();
    compact.set_hud_mode(HudMode::Compact);
    assert_no_forbidden(&compact, "compact");

    // With a slash popup open + a notice + an error block.
    let mut busy = active_app();
    busy.set_input("/hu");
    busy.push_notice("notice text");
    busy.handle_agent_event(AgentEvent::Error {
        message: "provider exploded".to_string(),
        fatal: false,
    });
    assert_no_forbidden(&busy, "popup+error");
}

// ---------------------------------------------------------------------------
// HUD modes
// ---------------------------------------------------------------------------

#[test]
fn hud_mode_switch_via_slash_command_and_ctrl_b() {
    let mut app = active_app();
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
    assert!(joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));

    // /hud compact hides the panel
    app.set_input("/hud compact");
    let intents = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        intents.is_empty(),
        "hud is handled inside the app: {intents:?}"
    );
    assert_eq!(app.hud_mode(), HudMode::Compact);
    assert!(!joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));

    // /hud minimal
    app.set_input("/hud minimal");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.hud_mode(), HudMode::Minimal);
    let minimal_footer = render(&app, W_BIG, H_BIG)[29].clone();
    assert!(
        minimal_footer.contains("38.4%/200k"),
        "footer: {minimal_footer}"
    );
    assert!(
        !minimal_footer.contains("◈ 1/4"),
        "minimal hides chips: {minimal_footer}"
    );

    // /hud cockpit brings it back
    app.set_input("/hud cockpit");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
    assert!(joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));

    // Ctrl+B toggles cockpit -> compact and back.
    let out = app.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert!(out.is_empty());
    assert_eq!(app.hud_mode(), HudMode::Compact);
    assert!(!joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));
    app.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
    assert!(joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));
}

#[test]
fn set_hud_mode_and_minimal_hides_panel() {
    let mut app = active_app();
    app.set_hud_mode(HudMode::Minimal);
    assert_eq!(app.hud_mode(), HudMode::Minimal);
    let text = joined(&app, W_BIG, H_BIG);
    assert!(!text.contains("◈ PLAN"));
    app.set_hud_mode(HudMode::Cockpit);
    assert!(joined(&app, W_BIG, H_BIG).contains("◈ PLAN"));
}

// ---------------------------------------------------------------------------
// Footer
// ---------------------------------------------------------------------------

#[test]
fn footer_gauge_cache_and_cost() {
    let mut app = TuiApp::new(options());
    app.set_usage(
        Usage::from_parts(20_000, 1_000, 30_000, 2_000),
        76_800,
        200_000,
        0.0123,
    );
    let footer = render(&app, W_BIG, H_BIG)[29].clone();
    assert!(
        footer.trim_start().starts_with("▰▰▰▰▱▱▱▱▱▱  38.4%/200k"),
        "footer: {footer}"
    );
    assert!(footer.contains("cache 58%"), "footer: {footer}");
    assert!(footer.contains("$0.0123"), "footer: {footer}");
}

#[test]
fn footer_gauge_geometry_matches_spec() {
    assert_eq!(mini_bar(0, 0, 5), "▱▱▱▱▱");
    assert_eq!(mini_bar(1, 4, 5), "▰▱▱▱▱");
    assert_eq!(mini_bar(4, 4, 5), "▰▰▰▰▰");
    assert_eq!(format_window(200_000), "200k");
    assert_eq!(format_window(1_000_000), "1m");
    assert_eq!(format_window(1_500_000), "1.5m");
    assert_eq!(format_window(0), "0");
    // rounded cells
    let mut app = TuiApp::new(options());
    app.set_usage(Usage::default(), 200_000, 200_000, 0.0);
    let footer = render(&app, W_BIG, H_BIG)[29].clone();
    assert!(
        footer.trim_start().starts_with("▰▰▰▰▰▰▰▰▰▰ 100.0%/200k"),
        "footer: {footer}"
    );
    app.set_usage(Usage::default(), 0, 200_000, 0.0);
    let footer = render(&app, W_BIG, H_BIG)[29].clone();
    assert!(
        footer.trim_start().starts_with("▱▱▱▱▱▱▱▱▱▱   0.0%/200k"),
        "footer: {footer}"
    );
}

#[test]
fn footer_chips_hidden_with_panel_visible_and_shown_at_80() {
    let app = active_app();
    let big_footer = render(&app, W_BIG, H_BIG)[29].clone();
    assert!(
        !big_footer.contains("◈ 1/4"),
        "chips duplicated: {big_footer}"
    );
    assert!(
        !big_footer.contains("@explorer"),
        "chips duplicated: {big_footer}"
    );

    let small_footer = render(&app, W_SMALL, H_SMALL)[23].clone();
    assert!(
        small_footer.contains("◈ 1/4"),
        "chips missing: {small_footer}"
    );
    assert!(
        small_footer.contains("1 @explorer"),
        "chips missing: {small_footer}"
    );
    assert!(
        small_footer.contains("38.4%/200k"),
        "gauge missing: {small_footer}"
    );
}

// ---------------------------------------------------------------------------
// Startup screen
// ---------------------------------------------------------------------------

#[test]
fn startup_banner_summary_and_hint_without_skill_wall() {
    let mut opts = options();
    opts.startup_summary = "2 providers · 7 models · session ready".to_string();
    let app = TuiApp::new(opts);
    for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL)] {
        let lines = render(&app, w, h);
        let text = lines.join("\n");
        assert!(text.contains("2 providers · 7 models · session ready"));
        assert!(text.contains("◈  A G E N T   C O C K P I T"));
        assert!(text.contains("/model  ·  /theme  ·  /login  ·  /view  ·  /help"));
        assert!(text.contains("██████╗"));
        // Banner rows fit the terminal.
        for line in &lines {
            assert!(line.chars().count() <= w as usize);
        }
        // No 60-line list of skills / paths: the chat pane stays sparse.
        let chat_lines: Vec<&String> = lines
            .iter()
            .filter(|l| !l.trim().is_empty())
            .filter(|l| {
                if w >= 104 {
                    l.chars().nth(88) != Some('│')
                } else {
                    true
                }
            })
            .collect();
        assert!(
            chat_lines.len() < 16,
            "startup screen too busy: {chat_lines:#?}"
        );
        assert!(!text.contains("SKILL.md"), "skill wall present");
        assert!(!text.contains(".claude/skills"), "skill wall present");
    }
}

#[test]
fn startup_screen_disappears_once_a_message_exists() {
    let mut app = TuiApp::new(options());
    assert!(joined(&app, W_BIG, H_BIG).contains("██████╗"));
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "hello there".to_string(),
    }));
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("hello there"));
    assert!(!text.contains("E M B E R"));
}

// ---------------------------------------------------------------------------
// Streaming / live updates
// ---------------------------------------------------------------------------

#[test]
fn streaming_text_updates_live_and_finalizes_on_turn_finish() {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::TurnStarted {
        turn_id: "t".to_string(),
        session_id: "s".to_string(),
    });
    assert!(app.is_working());
    app.push_notice("session restored");
    assert_eq!(app.transcript_len(), 1);
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "Hello".to_string(),
    }));
    assert_eq!(app.transcript_len(), 2);
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: ", world".to_string(),
    }));
    assert_eq!(app.transcript_len(), 2, "deltas must append to one block");
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("Hello, world"), "streaming text: {text}");
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
        delta: "thinking hard".to_string(),
    }));
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("┆ thinking hard"), "thinking block: {text}");
    app.handle_agent_event(AgentEvent::TurnFinished {
        turn_id: "t".to_string(),
        session_id: "s".to_string(),
        text: "Hello, world".to_string(),
        stop_reason: "end_turn".to_string(),
        usage: Usage::from_parts(100, 20, 0, 0),
        cost_usd: 0.001,
    });
    assert!(!app.is_working());
    let text = joined(&app, W_BIG, H_BIG);
    assert_eq!(
        text.matches("Hello, world").count(),
        1,
        "final text must not be duplicated: {text}"
    );
    assert!(!text.contains("WORKING"));
    assert!(text.contains("$0.0010"));
}

#[test]
fn tool_events_render_compact_rows_and_errors() {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::ToolStarted {
        call_id: "c1".to_string(),
        name: "read_file".to_string(),
        arguments_preview: "src/main.rs".to_string(),
    });
    app.handle_agent_event(AgentEvent::ToolFinished {
        call_id: "c1".to_string(),
        name: "read_file".to_string(),
        is_error: false,
        output_preview: "fn main() {}".to_string(),
        duration_ms: 12,
    });
    app.handle_agent_event(AgentEvent::ToolFinished {
        call_id: "c2".to_string(),
        name: "bash".to_string(),
        is_error: true,
        output_preview: "permission denied".to_string(),
        duration_ms: 3,
    });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(
        text.contains("→ Read    src/main.rs") && text.contains("12ms"),
        "tool start+finish merged card: {text}"
    );
    assert!(
        text.contains("✗ bash    permission denied") && text.contains("3ms"),
        "tool error: {text}"
    );
}

#[test]
fn error_cancelled_info_and_compaction_events_render() {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::Error {
        message: "rate limited".to_string(),
        fatal: false,
    });
    app.handle_agent_event(AgentEvent::Info {
        message: "session saved".to_string(),
    });
    app.handle_agent_event(AgentEvent::Compaction {
        summary: "trimmed the tail".to_string(),
        pruned_entries: 4,
        tokens_before: 120_000,
        tokens_after: 40_000,
    });
    app.handle_agent_event(AgentEvent::Cancelled {
        turn_id: "t".to_string(),
    });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("✗ error · rate limited"), "error row: {text}");
    assert!(text.contains("session saved"), "info row: {text}");
    assert!(text.contains("◇ compaction"), "compaction row: {text}");
    assert!(
        text.contains("compacted 4 entries"),
        "compaction detail: {text}"
    );
    assert!(text.contains("cancelled"), "cancelled row: {text}");
    assert!(!app.is_working());
}

#[test]
fn usage_updated_event_tracks_tokens_and_cost() {
    let mut app = TuiApp::new(options());
    app.set_context_window(200_000);
    app.handle_agent_event(AgentEvent::UsageUpdated {
        usage: Usage::from_parts(20_000, 1_000, 30_000, 2_000),
        cost_usd: 0.5,
        model: "gpt-5-mini".to_string(),
    });
    let lines = render(&app, W_BIG, H_BIG);
    assert!(
        lines[0].contains("gpt-5-mini"),
        "model label should update: {}",
        lines[0]
    );
    let footer = lines[29].clone();
    assert!(footer.contains("26.5%/200k"), "footer: {footer}");
    assert!(footer.contains("cache 58%"), "footer: {footer}");
    assert!(footer.contains("$0.5000"), "footer: {footer}");

    app.handle_agent_event(AgentEvent::Compaction {
        summary: "checkpoint summary".to_string(),
        pruned_entries: 12,
        tokens_before: 53_000,
        tokens_after: 12_000,
    });
    let lines_after = render(&app, W_BIG, H_BIG);
    assert!(
        lines_after[29].contains("6.0%/200k"),
        "footer after compaction: {}",
        lines_after[29]
    );
}

#[test]
fn plan_updated_and_message_events_render() {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::PlanUpdated { plan: big_plan() });
    assert_eq!(app.plan().map(|p| p.progress()), Some((1, 4)));
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("✦") || text.contains("1/4"));
    app.handle_agent_event(AgentEvent::Message {
        message: porcupine_core::Message::assistant(vec![
            porcupine_core::ContentBlock::text("final answer"),
            porcupine_core::ContentBlock::thinking("some reasoning"),
            porcupine_core::ContentBlock::tool_call(
                "call-1",
                "grep",
                serde_json::json!({"pattern": "hud"}),
            ),
        ]),
    });
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("final answer"));
    assert!(text.contains("◇ thought · 1 line"));
    assert!(text.contains("✱ Grep"));
}

#[test]
fn user_message_events_are_rendered_but_not_duplicated() {
    let mut app = TuiApp::new(options());
    app.set_input("hello");
    let _ = app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(joined(&app, W_BIG, H_BIG).contains("▎ hello"));
    app.handle_agent_event(AgentEvent::Message {
        message: porcupine_core::Message::user("hello"),
    });
    let text = joined(&app, W_BIG, H_BIG);
    assert_eq!(
        text.matches("▎ hello").count(),
        1,
        "duplicate user echo: {text}"
    );
}

#[test]
fn notices_are_rendered_and_multiline_notices_split() {
    let mut app = TuiApp::new(options());
    app.push_notice("first notice\nsecond notice");
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("· first notice"));
    assert!(text.contains("· second notice"));
}

#[test]
fn clear_transcript_and_load_history() {
    let mut app = TuiApp::new(options());
    app.push_notice("to be cleared");
    assert!(app.transcript_len() > 0);
    app.clear_transcript();
    assert_eq!(app.transcript_len(), 0);
    assert!(joined(&app, W_BIG, H_BIG).contains("██████╗"));

    let messages = vec![
        porcupine_core::Message::user("what changed?"),
        porcupine_core::Message::assistant(vec![
            porcupine_core::ContentBlock::text("three files changed"),
            porcupine_core::ContentBlock::thinking("scanning the diff"),
            porcupine_core::ContentBlock::tool_call(
                "c1",
                "read_file",
                serde_json::json!({"path": "a.rs"}),
            ),
            porcupine_core::ContentBlock::tool_result(
                "c1",
                Some("read_file".to_string()),
                "fn main() {}",
                false,
            ),
        ]),
        porcupine_core::Message::system("restored from session"),
    ];
    app.load_history(&messages);
    // 1 user + text + thinking + deduplicated tool card + system notice
    assert_eq!(app.transcript_len(), 5);
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("▎ what changed?"));
    assert!(text.contains("three files changed"));
    assert!(text.contains("◇ thought · 1 line"));
    assert!(text.contains("→ Read"));
    assert!(text.contains("· restored from session"));
}

// ---------------------------------------------------------------------------
// Autocomplete popup
// ---------------------------------------------------------------------------

#[test]
fn slash_autocomplete_popup_appears_and_narrows() {
    let mut app = TuiApp::new(options());
    app.push_notice("marker");
    app.set_input("/h");
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("/hud"), "popup missing: {text}");
    assert!(text.contains("/help"), "popup missing: {text}");
    assert!(!text.contains("/model"), "unrelated command shown: {text}");
    assert!(
        text.contains("switch HUD layout"),
        "description missing: {text}"
    );

    app.set_input("/mo");
    let text = joined(&app, W_BIG, H_BIG);
    assert!(text.contains("/model"), "popup missing: {text}");
    assert!(text.contains("active model"), "description missing: {text}");
    assert!(!text.contains("switch HUD layout"));

    app.set_input("/hud ");
    let text = joined(&app, W_BIG, H_BIG);
    assert!(
        !text.contains("switch HUD layout"),
        "popup should close after a space"
    );

    app.set_input("plain text");
    assert!(!joined(&app, W_BIG, H_BIG).contains("switch HUD layout"));
}

#[test]
fn autocomplete_popup_keeps_every_line_within_width() {
    let mut app = TuiApp::new(options());
    app.set_input("/");
    for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL)] {
        let lines = render_full(&app, w, h);
        for line in &lines {
            assert_eq!(
                line.chars().count(),
                w as usize,
                "line width changed: {line:?}"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Scrolling / wrapping / wrapping overflow
// ---------------------------------------------------------------------------

#[test]
fn scrolling_moves_the_transcript_window() {
    let mut app = TuiApp::new(options());
    for i in 0..40 {
        app.push_notice(&format!("notice line {i}"));
    }
    let before = render(&app, W_BIG, H_BIG);
    assert!(before.iter().any(|l| l.contains("notice line 39")));
    assert!(!before.iter().any(|l| l.contains("notice line 0")));

    app.scroll_up(5);
    let after = render(&app, W_BIG, H_BIG);
    assert!(
        after.iter().any(|l| l.contains("notice line 34")),
        "scrolled window missing older line: {after:#?}"
    );

    app.scroll_down(100);
    let tail = render(&app, W_BIG, H_BIG);
    assert!(tail.iter().any(|l| l.contains("notice line 39")));

    app.scroll_up(1000);
    let top = render(&app, W_BIG, H_BIG);
    assert!(top.iter().any(|l| l.contains("notice line 0")), "{top:#?}");
}

#[test]
fn long_lines_wrap_without_overflow() {
    let mut app = TuiApp::new(options());
    let long = "word ".repeat(200);
    app.push_notice(&long);
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "x".repeat(2000),
    }));
    app.set_input(&"y".repeat(500));
    for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL)] {
        let lines = render_full(&app, w, h);
        for line in &lines {
            assert_eq!(
                line.chars().count(),
                w as usize,
                "line overflowed: {line:?}"
            );
        }
    }
    // The composer grew (up to 6 rows) for a wrapped input.
    let lines = render(&app, W_BIG, H_BIG);
    let bottom_row = H_BIG as usize - 2;
    let top_row = lines[..bottom_row]
        .iter()
        .rposition(|l| l.starts_with('─') && l.contains('┴'))
        .expect("composer top hairline");
    assert!(
        bottom_row - top_row >= 3,
        "composer should grow: {lines:#?}"
    );
    assert!(bottom_row - top_row <= 5, "composer capped at 6 rows");
}

#[test]
fn every_rendered_line_is_within_terminal_width() {
    let states: Vec<TuiApp> = vec![
        TuiApp::new(options()),
        active_app(),
        {
            let mut a = active_app();
            a.set_hud_mode(HudMode::Compact);
            a
        },
        {
            let mut a = active_app();
            a.set_hud_mode(HudMode::Minimal);
            a
        },
        {
            let mut a = active_app();
            a.set_input("/");
            a
        },
    ];
    for app in &states {
        for (w, h) in [(W_BIG, H_BIG), (W_SMALL, H_SMALL), (104, 20), (60, 18)] {
            for line in render_full(app, w, h) {
                assert_eq!(line.chars().count(), w as usize);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small / odd geometries
// ---------------------------------------------------------------------------

#[test]
fn tight_widths_do_not_panic_and_keep_the_rail() {
    for (w, h) in [(104u16, 20u16), (100, 12), (60, 18), (40, 14), (20, 8)] {
        // At rest (not working), editor top border has only box-drawing chars.
        let mut app = active_app();
        app.set_working(false);
        let lines = render_full(&app, w, h);
        assert_eq!(lines.len(), h as usize);
        for line in &lines {
            assert_eq!(line.chars().count(), w as usize);
        }
        let head: String = lines[0].clone();
        if w >= 40 {
            assert!(
                head.contains("PORCUPINE"),
                "header loses its wordmark at {w}x{h}: {head}"
            );
        }
    }
}

#[test]
fn panel_appears_exactly_at_104_columns() {
    let app = active_app();
    assert!(joined(&app, 104, 24).contains("◈ PLAN"));
    assert!(!joined(&app, 103, 24).contains("◈ PLAN"));
}

#[test]
fn theme_helpers_are_consistent() {
    assert_eq!(draw::format_window(200_000), "200k");
    assert_eq!(porcupine_tui::theme::BG_RGB, (11, 11, 14));
    assert_eq!(porcupine_tui::theme::PANEL_RGB, (18, 18, 22));
    assert_eq!(porcupine_tui::theme::BORDER_RGB, (52, 52, 60));
    assert_eq!(porcupine_tui::theme::ACCENT_RGB, (255, 122, 51));
    assert_eq!(porcupine_tui::theme::SUCCESS_RGB, (52, 211, 153));
    assert_eq!(porcupine_tui::theme::WARNING_RGB, (251, 191, 36));
    assert_eq!(porcupine_tui::theme::ERROR_RGB, (248, 113, 113));
    assert_eq!(porcupine_tui::theme::TEXT_RGB, (228, 228, 231));
    assert_eq!(porcupine_tui::theme::MUTED_RGB, (161, 161, 170));
}

const ALL_STATUSES: [PlanStepStatus; 8] = [
    PlanStepStatus::Pending,
    PlanStepStatus::Active,
    PlanStepStatus::Verifying,
    PlanStepStatus::Done,
    PlanStepStatus::Failed,
    PlanStepStatus::Blocked,
    PlanStepStatus::Cancelled,
    PlanStepStatus::Skipped,
];

// helpers --------------------------------------------------------------------

fn key(code: KeyCode, mods: KeyModifiers) -> crossterm::event::KeyEvent {
    crossterm::event::KeyEvent::new(code, mods)
}

use crossterm::event::KeyModifiers;
