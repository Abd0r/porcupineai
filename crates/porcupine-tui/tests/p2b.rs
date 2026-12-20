//! Sprint P2B TUI surface: the `/help` razor-straight two-column layout and the
//! new ergonomics commands (`/view`, `/trace`, `/auto`, `/reasoning`,
//! `/parity`).

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use porcupine_core::{AgentEvent, HudMode, InteractionMode, StreamEvent, ThinkingLevel};
use porcupine_tui::commands::{
    help_lines, HELP_COLUMNS, HELP_COLUMN_STOP, HELP_COLUMN_STOP_2, HELP_GUTTER, HELP_MAX_ROWS,
    HELP_MAX_WIDTH, HELP_NAME_WIDTH, HELP_ROW_WIDTH, SLASH_COMMANDS,
};
use porcupine_tui::{TuiApp, TuiIntent, TuiOptions};

fn options() -> TuiOptions {
    TuiOptions {
        cwd: std::path::PathBuf::from("/home/dev/porcupine"),
        git_branch: Some("main".to_string()),
        model_label: "claude-sonnet-4".to_string(),
        thinking_level: ThinkingLevel::Medium,
        mode: InteractionMode::Auto,
        hud_mode: HudMode::Cockpit,
        version: "0.1.0".to_string(),
        startup_summary: "3 providers · 42 models · session s-1 · no plan".to_string(),
    }
}

fn app() -> TuiApp {
    TuiApp::new(options())
}

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: mods,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

fn submit(app: &mut TuiApp, line: &str) -> Vec<TuiIntent> {
    app.set_input(line);
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE))
}

// ---------------------------------------------------------------------------
// /help layout
// ---------------------------------------------------------------------------

#[test]
fn help_rows_are_a_fixed_width_three_column_grid() {
    let lines = help_lines();
    let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
    assert!(
        lines.len() >= rows,
        "expected {rows} command rows, got {}",
        lines.len()
    );
    assert!(
        lines.len() <= HELP_MAX_ROWS,
        "help is {} rows; must stay at or under {HELP_MAX_ROWS}",
        lines.len()
    );

    for (i, line) in lines.iter().take(rows).enumerate() {
        // Every command row is a clean rectangle: exactly HELP_ROW_WIDTH cells.
        let w: usize = unicode_width(line);
        assert!(
            w <= HELP_MAX_WIDTH,
            "row {i} is {w} cells (max {HELP_MAX_WIDTH}): {line:?}"
        );
        assert_eq!(
            w, HELP_ROW_WIDTH,
            "row {i} is ragged ({w} != {HELP_ROW_WIDTH}): {line:?}"
        );
        // The second and third cells start at the same fixed cell on every row.
        for (col, stop) in [(1usize, HELP_COLUMN_STOP), (2, HELP_COLUMN_STOP_2)] {
            let Some(cmd) = SLASH_COMMANDS.get(i * HELP_COLUMNS + col) else {
                continue;
            };
            let tail: String = line.chars().skip(stop).take(HELP_NAME_WIDTH).collect();
            assert!(
                tail.starts_with(&format!("/{}", cmd.name)),
                "row {i}: column {col} does not start at cell {stop}: \
tail={tail:?} line={line:?}"
            );
        }
    }
}

#[test]
fn help_left_column_is_aligned_on_every_row() {
    let lines = help_lines();
    let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
    for (i, line) in lines.iter().take(rows).enumerate() {
        // First cell starts at the HELP_GUTTER cell: `commands: ` on row 0, its
        // blank equivalent after.
        let head: String = line
            .chars()
            .skip(HELP_GUTTER)
            .take(HELP_NAME_WIDTH)
            .collect();
        let left = &SLASH_COMMANDS[i * HELP_COLUMNS];
        assert!(
            head.starts_with(&format!("/{}", left.name)),
            "row {i}: left column does not start at cell {HELP_GUTTER}: {line:?}"
        );
        // Row 0 leads with the heading, the rest are blank in that gutter.
        if i == 0 {
            assert!(line.starts_with("commands:"), "{line:?}");
        } else {
            assert!(
                line.starts_with("         "),
                "row {i} gutter is not blank: {line:?}"
            );
        }
    }
}

#[test]
fn help_legend_is_one_row_inside_the_chat_pane() {
    let lines = help_lines();
    let legend = lines.last().expect("legend row");
    assert!(legend.starts_with("Ctrl+"), "{legend:?}");
    assert!(
        unicode_width(legend) <= HELP_MAX_WIDTH,
        "legend is {} cells: {legend}",
        unicode_width(legend)
    );
    let joined = lines.join("\n");
    for key in [
        "Ctrl+T thinking",
        "Ctrl+O tools",
        "Ctrl+B cockpit",
        "Esc cancel",
    ] {
        assert!(joined.contains(key), "missing {key} in {joined}");
    }
}

#[test]
fn the_five_p2b_commands_are_in_the_catalog_and_autocomplete() {
    let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
    for expected in ["view", "trace", "auto", "reasoning", "parity"] {
        assert!(
            names.contains(&expected),
            "missing /{expected} in {names:?}"
        );
    }
    // Prefix completion reaches every one of them.
    for (prefix, expected) in [
        ("/view", "view"),
        ("/trace", "trace"),
        ("/parity", "parity"),
    ] {
        let hits = porcupine_tui::commands::autocomplete_matches(prefix);
        assert!(
            hits.iter().any(|c| c.name == expected),
            "/{expected} not reachable from {prefix}"
        );
    }
    assert!(!porcupine_tui::commands::autocomplete_matches("/auto").is_empty());
    assert!(!porcupine_tui::commands::autocomplete_matches("/reas").is_empty());
}

#[test]
fn help_renders_all_three_columns_on_a_120x30_screen() {
    let mut a = app();
    let out = submit(&mut a, "/help");
    assert!(out.is_empty(), "/help is handled locally: {out:?}");
    let rows = render_rows(&a, 120, 32);
    let text = rows.join("\n");
    assert!(text.contains("commands:"), "{text}");
    assert!(text.contains("/hud"), "{text}");
    assert!(text.contains("/parity"), "{text}");
    assert!(text.contains("/view"), "{text}");
    // The second and third columns are present on the row that carries `/hud`.
    let hud_row = rows
        .iter()
        .find(|r| r.contains("/hud"))
        .expect("row with /hud");
    assert!(
        hud_row.contains(&format!("/{}", SLASH_COMMANDS[1].name)),
        "second column missing on the /hud row: {hud_row:?}"
    );
    assert!(
        hud_row.contains(&format!("/{}", SLASH_COMMANDS[2].name)),
        "third column missing on the /hud row: {hud_row:?}"
    );
}

// ---------------------------------------------------------------------------
// /view
// ---------------------------------------------------------------------------

#[test]
fn view_toggles_thinking_and_tools_together() {
    let mut a = app();
    assert!(!a.thinking_expanded());
    assert!(!a.tools_expanded());

    let out = submit(&mut a, "/view");
    assert!(out.is_empty(), "/view is TUI-local: {out:?}");
    assert!(a.thinking_expanded(), "/view must expand thinking");
    assert!(a.tools_expanded(), "/view must expand tools");
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(text.contains("view: expanded"), "{text}");

    let out = submit(&mut a, "/view");
    assert!(out.is_empty(), "/view is TUI-local: {out:?}");
    assert!(!a.thinking_expanded(), "/view must collapse thinking");
    assert!(!a.tools_expanded(), "/view must collapse tools");
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(text.contains("view: compact"), "{text}");
}

#[test]
fn view_expands_when_only_one_surface_is_expanded() {
    let mut a = app();
    a.toggle_thinking_expanded();
    assert!(a.thinking_expanded() && !a.tools_expanded());
    let _ = submit(&mut a, "/view");
    assert!(
        a.thinking_expanded() && a.tools_expanded(),
        "/view must expand both when only one is expanded"
    );
}

// ---------------------------------------------------------------------------
// /trace
// ---------------------------------------------------------------------------

#[test]
fn trace_toggles_and_appends_notice_rows_per_event() {
    let mut a = app();
    assert!(!a.trace_enabled(), "trace must default to off");

    let out = submit(&mut a, "/trace");
    assert!(out.is_empty(), "/trace is TUI-local: {out:?}");
    assert!(a.trace_enabled());
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(text.contains("trace: on"), "{text}");

    a.handle_agent_event(AgentEvent::TurnStarted {
        turn_id: "t1".to_string(),
        session_id: "s1".to_string(),
    });
    a.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "hello".to_string(),
    }));
    a.handle_agent_event(AgentEvent::ToolStarted {
        call_id: "c1".to_string(),
        name: "bash".to_string(),
        arguments_preview: "ls".to_string(),
    });
    a.handle_agent_event(AgentEvent::ToolFinished {
        call_id: "c1".to_string(),
        name: "bash".to_string(),
        is_error: false,
        output_preview: "ok".to_string(),
        duration_ms: 12,
    });
    let text = render_rows(&a, 120, 40).join("\n");
    assert!(text.contains("[trace]"), "no trace rows: {text}");
    assert!(text.contains("[trace] text delta"), "{text}");
    assert!(text.contains("[trace] tool_start bash"), "{text}");
    assert!(text.contains("[trace] tool_finished bash ok"), "{text}");

    let out = submit(&mut a, "/trace");
    assert!(out.is_empty());
    assert!(!a.trace_enabled());
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(text.contains("trace: off"), "{text}");
}

#[test]
fn trace_off_emits_no_trace_rows() {
    let mut a = app();
    a.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "quiet".to_string(),
    }));
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(!text.contains("[trace]"), "trace rows leaked: {text}");
}

// ---------------------------------------------------------------------------
// /auto, /reasoning, /parity
// ---------------------------------------------------------------------------

#[test]
fn auto_emits_a_mode_slash_intent() {
    let mut a = app();
    let out = submit(&mut a, "/auto");
    assert_eq!(
        out,
        vec![TuiIntent::Slash {
            name: "mode".to_string(),
            args: "auto".to_string(),
        }]
    );
}

#[test]
fn reasoning_is_an_alias_for_thinking() {
    // No args: opens the thinking-level picker (no intent emitted, modal open).
    let mut a = app();
    let out = submit(&mut a, "/reasoning");
    assert!(out.is_empty(), "/reasoning opens a picker: {out:?}");
    let _ = render_rows(&a, 120, 30);

    // With an arg: emits exactly what `/thinking <arg>` emits.
    let mut a = app();
    let mut b = app();
    let alias = submit(&mut a, "/reasoning HIGH");
    let direct = submit(&mut b, "/thinking HIGH");
    assert_eq!(alias, direct, "/reasoning must alias /thinking");
    assert_eq!(alias, vec![TuiIntent::SetThinking("high".to_string())]);
}

#[test]
fn parity_emits_a_slash_intent_with_args() {
    let mut a = app();
    assert_eq!(
        submit(&mut a, "/parity"),
        vec![TuiIntent::Slash {
            name: "parity".to_string(),
            args: String::new(),
        }]
    );
    let mut a = app();
    assert_eq!(
        submit(&mut a, "/parity   json  "),
        vec![TuiIntent::Slash {
            name: "parity".to_string(),
            args: "json".to_string(),
        }]
    );
}

#[test]
fn no_emoji_in_the_new_p2b_surfaces() {
    let mut a = app();
    let _ = submit(&mut a, "/help");
    let _ = submit(&mut a, "/trace");
    let _ = submit(&mut a, "/view");
    let text = render_rows(&a, 120, 40).join("\n");
    for ch in text.chars() {
        assert!(
            (ch as u32) < 0x2F00,
            "pictographic/emoji character U+{:04X} in the P2B screen",
            ch as u32
        );
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn unicode_width(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

fn render_rows(app: &TuiApp, w: u16, h: u16) -> Vec<String> {
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).expect("backend");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let mut rows = Vec::new();
    for y in 0..h {
        let mut line = String::new();
        for x in 0..w {
            line.push_str(buf[(x, y)].symbol());
        }
        rows.push(line);
    }
    rows
}
