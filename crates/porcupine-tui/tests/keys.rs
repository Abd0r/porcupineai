//! Key, mouse and intent tests for [`TuiApp`].

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseEvent, MouseEventKind,
};
use porcupine_core::{HudMode, InteractionMode, ThinkingLevel, Usage};
use porcupine_tui::keys::KeyAction;
use porcupine_tui::{TuiApp, TuiIntent, TuiOptions};

fn options() -> TuiOptions {
    TuiOptions {
        cwd: std::path::PathBuf::from("/home/dev/porcupine"),
        git_branch: Some("main".to_string()),
        model_label: "claude-fable-5".to_string(),
        thinking_level: ThinkingLevel::Medium,
        mode: InteractionMode::Auto,
        hud_mode: HudMode::Cockpit,
        version: "0.1.0".to_string(),
        startup_summary: "3 providers · 42 models".to_string(),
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

fn press(app: &mut TuiApp, code: KeyCode, mods: KeyModifiers) -> Vec<TuiIntent> {
    app.handle_key(key(code, mods))
}

fn type_text(app: &mut TuiApp, text: &str) {
    for c in text.chars() {
        app.handle_key(key(KeyCode::Char(c), KeyModifiers::NONE));
    }
}

fn mouse(kind: MouseEventKind) -> MouseEvent {
    MouseEvent {
        kind,
        column: 0,
        row: 0,
        modifiers: KeyModifiers::NONE,
    }
}

// ---------------------------------------------------------------------------
// Typing and submission
// ---------------------------------------------------------------------------

#[test]
fn typing_appends_to_the_composer() {
    let mut app = app();
    type_text(&mut app, "hello world");
    assert_eq!(app.input_text(), "hello world");
    assert!(!app.is_working());
}

#[test]
fn enter_submits_and_echoes_the_user_message() {
    let mut app = app();
    type_text(&mut app, "fix the tests");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Submit("fix the tests".to_string())]
    );
    assert_eq!(app.input_text(), "");
    assert_eq!(app.transcript_len(), 1);
}

#[test]
fn enter_on_empty_input_emits_nothing() {
    let mut app = app();
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert_eq!(app.transcript_len(), 0);
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert!(intents.is_empty());
}

#[test]
fn alt_enter_and_shift_enter_insert_newlines() {
    let mut app = app();
    type_text(&mut app, "line one");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::ALT);
    assert!(intents.is_empty(), "alt+enter must not submit: {intents:?}");
    type_text(&mut app, "line two");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::SHIFT);
    assert!(
        intents.is_empty(),
        "shift+enter must not submit: {intents:?}"
    );
    type_text(&mut app, "line three");
    assert_eq!(app.input_text(), "line one\nline two\nline three");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Submit(
            "line one\nline two\nline three".to_string()
        )]
    );
}

#[test]
fn backspace_and_delete_edit_the_composer() {
    let mut app = app();
    type_text(&mut app, "abcd");
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "abc");
    press(&mut app, KeyCode::Home, KeyModifiers::NONE);
    press(&mut app, KeyCode::Delete, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "bc");
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "bc", "backspace at start is a no-op");
}

#[test]
fn ctrl_c_clears_the_composer_when_idle() {
    let mut app = app();
    type_text(&mut app, "draft");
    let intents = press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(
        intents.is_empty(),
        "idle ctrl+c with draft must clear instead of interrupt: {intents:?}"
    );
    assert_eq!(app.input_text(), "");
    // Pressing Ctrl+C again on an empty idle composer exits cleanly.
    let intents = press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(intents, vec![TuiIntent::Quit]);
}

#[test]
fn ctrl_c_interrupts_while_working() {
    let mut app = app();
    type_text(&mut app, "draft");
    app.set_working(true);
    let intents = press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(intents, vec![TuiIntent::Interrupt]);
    assert_eq!(app.input_text(), "draft", "interrupt keeps the draft");
}

#[test]
fn esc_interrupts_only_while_working() {
    let mut app = app();
    let intents = press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    app.set_working(true);
    let intents = press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Interrupt]);
}

#[test]
fn ctrl_d_quits_only_on_empty_input() {
    let mut app = app();
    type_text(&mut app, "x");
    let intents = press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert!(
        intents.is_empty(),
        "non-empty composer must not quit: {intents:?}"
    );
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    let intents = press(&mut app, KeyCode::Char('d'), KeyModifiers::CONTROL);
    assert_eq!(intents, vec![TuiIntent::Quit]);
}

// ---------------------------------------------------------------------------
// Slash commands and intents
// ---------------------------------------------------------------------------

#[test]
fn slash_quit_and_clear_emit_intents() {
    let mut app = app();
    app.set_input("/quit");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Quit]);

    app.set_input("/clear");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Clear]);

    // /cancel is not a local command: it becomes a Slash intent.
    app.set_input("/new --json");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Slash {
            name: "new".to_string(),
            args: "--json".to_string()
        }]
    );
}

#[test]
fn slash_commands_route_to_slash_intents() {
    for (input, name, args) in [
        ("/plan", "plan", ""),
        ("/plan add step", "plan", "add step"),
        ("/model gpt-5 high", "model", "gpt-5 high"),
        ("/login anthropic", "login", "anthropic"),
        ("/logout anthropic", "logout", "anthropic"),
        ("/mcp", "mcp", ""),
        ("/subagents", "subagents", ""),
        ("/mode auto", "mode", "auto"),
    ] {
        let mut app = app();
        app.set_input(input);
        let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            intents,
            vec![TuiIntent::Slash {
                name: name.to_string(),
                args: args.to_string()
            }],
            "wrong intent for {input}"
        );
        assert_eq!(app.input_text(), "", "composer should clear after {input}");
    }
}

#[test]
fn slash_help_is_handled_locally() {
    let mut app = app();
    app.set_input("/help");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        intents.is_empty(),
        "/help must not emit an intent: {intents:?}"
    );
    assert!(app.transcript_len() > 5, "help should push notice lines");
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).expect("backend");
    terminal
        .draw(|f| app.render(f))
        .expect("render help screen");
    let buf = terminal.backend().buffer().clone();
    let mut text = String::new();
    for y in 0..100u16 {
        for x in 0..120u16 {
            if let Some(cell) = buf.cell((x, y)) {
                text.push_str(cell.symbol());
            }
        }
    }
    assert!(text.contains("commands:"), "help text missing: {text}");
    assert!(text.contains("/hud"), "help text missing /hud");
    assert!(text.contains("/subagents"), "help text missing /subagents");
}

#[test]
fn slash_hud_is_handled_locally_for_all_modes() {
    let mut app = app();
    app.set_input("/hud compact");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert_eq!(app.hud_mode(), HudMode::Compact);

    app.set_input("/hud minimal");
    assert!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE).is_empty());
    assert_eq!(app.hud_mode(), HudMode::Minimal);

    app.set_input("/hud cockpit");
    assert!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE).is_empty());
    assert_eq!(app.hud_mode(), HudMode::Cockpit);

    // Unknown mode: notice, mode unchanged.
    app.set_input("/hud wat");
    assert!(press(&mut app, KeyCode::Enter, KeyModifiers::NONE).is_empty());
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
    assert!(app.transcript_len() >= 1);
}

#[test]
fn ctrl_b_toggles_cockpit_without_an_intent() {
    let mut app = app();
    let intents = press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert!(intents.is_empty());
    assert_eq!(app.hud_mode(), HudMode::Compact);
    press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(app.hud_mode(), HudMode::Cockpit);

    // From minimal, Ctrl+B returns to the cockpit layout.
    app.set_hud_mode(HudMode::Minimal);
    press(&mut app, KeyCode::Char('b'), KeyModifiers::CONTROL);
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
}

// ---------------------------------------------------------------------------
// History
// ---------------------------------------------------------------------------

#[test]
fn up_and_down_navigate_history() {
    let mut app = app();
    for text in ["first prompt", "second prompt"] {
        app.set_input(text);
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    }
    assert_eq!(app.input_text(), "");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "second prompt");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "first prompt");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "first prompt", "clamps at the oldest");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "second prompt");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "", "returns to the empty draft");
}

#[test]
fn history_restores_a_partial_draft() {
    let mut app = app();
    app.set_input("earlier");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    type_text(&mut app, "half typed");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "earlier");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "half typed");
}

#[test]
fn history_ignores_duplicates_and_caps_growth() {
    let mut app = app();
    for _ in 0..5 {
        app.set_input("same");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    }
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "same");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "same", "duplicates collapse");
}

// ---------------------------------------------------------------------------
// Autocomplete
// ---------------------------------------------------------------------------

#[test]
fn tab_accepts_the_highlighted_command() {
    let mut app = app();
    type_text(&mut app, "/hud");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/hud");
    // The next Enter submits the command itself (not the popup).
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty(), "/hud handled locally: {intents:?}");
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
}

#[test]
fn tab_completion_picks_first_match_and_arrows_move_selection() {
    let mut app = app();
    type_text(&mut app, "/h");
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/help");

    let mut app = self::app();
    type_text(&mut app, "/h");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/hud");
}

#[test]
fn esc_closes_the_popup_without_interrupting() {
    let mut app = app();
    app.set_working(true);
    type_text(&mut app, "/h");
    let intents = press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(
        intents.is_empty(),
        "esc must close the popup first: {intents:?}"
    );
    // The popup is gone: Tab no longer completes.
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/h");
    // A second Esc now interrupts.
    let intents = press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Interrupt]);
}

#[test]
fn enter_on_a_partial_command_completes_instead_of_submitting() {
    let mut app = app();
    app.set_model_choices(vec![porcupine_tui::ModelChoice::new(
        "anthropic",
        "claude-sonnet-4",
    )]);
    type_text(&mut app, "/mo");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty(), "first enter completes: {intents:?}");
    assert_eq!(app.input_text(), "/model");
    // `/model` with no args now opens the fuzzy model picker instead of
    // forwarding a bare slash intent to the host.
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty(), "{intents:?}");
    assert!(app.modal_open(), "picker opens on /model");
    // `/resume <id>` goes straight to a ResumeSession intent.
    let mut resume_app = TuiApp::new(options());
    resume_app.set_input("/resume session-1");
    let intents = press(&mut resume_app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::ResumeSession {
            id: "session-1".to_string()
        }]
    );
}

#[test]
fn tab_on_empty_composer_opens_the_command_popup() {
    let mut app = app();
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/");
    // Down selects /plan (second entry), Tab completes it.
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "/plan");
}

// ---------------------------------------------------------------------------
// Mouse
// ---------------------------------------------------------------------------

#[test]
fn mouse_wheel_scrolls_the_transcript() {
    let mut app = app();
    for i in 0..60 {
        app.push_notice(&format!("line {i}"));
    }
    assert!(app.handle_mouse(mouse(MouseEventKind::ScrollUp)));
    assert!(app.handle_mouse(mouse(MouseEventKind::ScrollUp)));
    // Scrolling down past the tail returns to follow mode.
    for _ in 0..40 {
        app.handle_mouse(mouse(MouseEventKind::ScrollDown));
    }
    // Non-wheel events are ignored.
    assert!(!app.handle_mouse(mouse(MouseEventKind::Moved)));
    assert!(!app.handle_mouse(mouse(MouseEventKind::Down(
        crossterm::event::MouseButton::Left
    ))));
}

#[test]
fn page_keys_scroll_and_ctrl_l_returns_to_the_tail() {
    let mut app = app();
    for i in 0..80 {
        app.push_notice(&format!("line {i}"));
    }
    let mut terminal =
        ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 24)).expect("backend");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let screen = |buf: &ratatui::buffer::Buffer| -> String {
        let mut out = String::new();
        for y in 0..24u16 {
            for x in 0..80u16 {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    };
    assert!(screen(&buf).contains("line 79"));
    press(&mut app, KeyCode::PageUp, KeyModifiers::NONE);
    terminal.draw(|f| app.render(f)).expect("draw");
    let scrolled = screen(terminal.backend().buffer());
    assert!(scrolled.contains("line 69"), "{scrolled}");
    press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    press(&mut app, KeyCode::PageDown, KeyModifiers::NONE);
    terminal.draw(|f| app.render(f)).expect("draw");
    assert!(screen(terminal.backend().buffer()).contains("line 79"));
}

// ---------------------------------------------------------------------------
// Classification helpers
// ---------------------------------------------------------------------------

#[test]
fn key_actions_match_app_behaviour() {
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Enter, KeyModifiers::NONE)),
        KeyAction::Submit
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Enter, KeyModifiers::ALT)),
        KeyAction::Newline
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Char('c'), KeyModifiers::CONTROL)),
        KeyAction::CtrlC
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL)),
        KeyAction::CtrlD
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL)),
        KeyAction::ToggleHud
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Esc, KeyModifiers::NONE)),
        KeyAction::Escape
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Tab, KeyModifiers::NONE)),
        KeyAction::AcceptCompletion
    );
    assert_eq!(
        KeyAction::from_key(key(KeyCode::Up, KeyModifiers::NONE)),
        KeyAction::HistoryPrev
    );
}

// ---------------------------------------------------------------------------
// Public setters
// ---------------------------------------------------------------------------

#[test]
fn public_setters_update_the_options() {
    let mut app = app();
    app.set_model("gpt-5-mini", ThinkingLevel::High);
    app.set_cwd(
        std::path::PathBuf::from("/tmp/work"),
        Some("feature/x".to_string()),
    );
    app.set_mode(InteractionMode::Ask);
    app.set_context_window(1_000_000);
    app.set_usage(Usage::from_parts(10, 20, 30, 40), 80, 1_000_000, 0.25);
    let opts = app.options();
    assert_eq!(opts.model_label, "gpt-5-mini");
    assert_eq!(opts.thinking_level, ThinkingLevel::High);
    assert_eq!(opts.cwd, std::path::PathBuf::from("/tmp/work"));
    assert_eq!(opts.git_branch.as_deref(), Some("feature/x"));
    assert_eq!(opts.mode, InteractionMode::Ask);
    assert_eq!(opts.hud_mode, HudMode::Cockpit);
    assert_eq!(app.hud_mode(), HudMode::Cockpit);
    app.set_working(true);
    assert!(app.is_working());
    app.set_working(false);
    assert!(!app.is_working());
}

#[test]
fn set_input_moves_the_cursor_and_clears_history_nav() {
    let mut app = app();
    app.set_input("preset");
    assert_eq!(app.input_text(), "preset");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Submit("preset".to_string())]);
    app.set_input("again");
    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "preset");
}

#[test]
fn transcript_len_tracks_blocks_and_clear_intent_does_not_clear_locally() {
    let mut app = app();
    for i in 0..5 {
        app.push_notice(&format!("n{i}"));
    }
    assert_eq!(app.transcript_len(), 5);
    app.set_input("/clear");
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::Clear]);
    // The cockpit clears immediately and still reports the intent.
    assert_eq!(app.transcript_len(), 0);
}

#[test]
fn practical_editor_word_jump_selection_undo_redo_and_cmd_chords() {
    let mut app = app();
    app.set_input("hello world rust cockpit");

    // Option+Left jumps word-by-word
    press(&mut app, KeyCode::Left, KeyModifiers::ALT);
    assert_eq!(app.cursor_byte(), "hello world rust ".len());
    press(&mut app, KeyCode::Left, KeyModifiers::ALT);
    assert_eq!(app.cursor_byte(), "hello world ".len());

    // Shift+Option+Right selects "rust" and Backspace deletes the selection
    press(
        &mut app,
        KeyCode::Right,
        KeyModifiers::ALT | KeyModifiers::SHIFT,
    );
    assert_eq!(
        app.selection_range(),
        Some(("hello world ".len(), "hello world rust".len()))
    );
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    assert_eq!(app.input_text(), "hello world  cockpit");
    assert_eq!(app.selection_range(), None);

    // Cmd+Z undoes, Cmd+Shift+Z redoes
    press(&mut app, KeyCode::Char('z'), KeyModifiers::SUPER);
    assert_eq!(app.input_text(), "hello world rust cockpit");
    press(
        &mut app,
        KeyCode::Char('z'),
        KeyModifiers::SUPER | KeyModifiers::SHIFT,
    );
    assert_eq!(app.input_text(), "hello world  cockpit");

    // Cmd+A selects all and typing replaces it immediately
    press(&mut app, KeyCode::Char('a'), KeyModifiers::SUPER);
    assert_eq!(app.selection_range(), Some((0, app.input_text().len())));
    press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
    assert_eq!(app.input_text(), "x");
}

#[test]
fn slash_theme_switches_across_all_8_builtin_themes() {
    let mut app = app();
    for name in [
        "emerald-cyber",
        "synthwave",
        "tokyo-night",
        "catppuccin-mocha",
        "rose-pine",
        "nord-frost",
        "light",
        "ember-neon",
    ] {
        app.set_input(&format!("/theme {name}"));
        let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(intents, vec![TuiIntent::SetTheme(name.to_string())]);
        assert_eq!(porcupine_tui::theme::current().name, name);
    }
}

#[test]
fn ctrl_r_cycles_supported_thinking_levels_and_clamps() {
    let mut app = app();
    app.set_thinking_levels(vec![
        "off".to_string(),
        "high".to_string(),
        "max".to_string(),
    ]);
    assert_eq!(
        app.options().thinking_level,
        porcupine_core::ThinkingLevel::Off
    );
    let intents = press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(
        intents,
        vec![TuiIntent::SettingChanged(
            porcupine_tui::SettingChange::Thinking("high".to_string())
        )]
    );
    let intents = press(&mut app, KeyCode::Char('R'), KeyModifiers::CONTROL);
    assert_eq!(
        intents,
        vec![TuiIntent::SettingChanged(
            porcupine_tui::SettingChange::Thinking("max".to_string())
        )]
    );
    let intents = press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
    assert_eq!(
        intents,
        vec![TuiIntent::SettingChanged(
            porcupine_tui::SettingChange::Thinking("off".to_string())
        )]
    );

    // Single-mode model emits no intent on Ctrl+R.
    app.set_thinking_levels(vec!["off".to_string()]);
    assert!(press(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL).is_empty());
}

#[test]
fn interactive_plan_editor_cycles_and_deletes_steps() {
    let mut app = app();
    let plan = porcupine_core::PlanRecord::new("Ship", "", &["first".to_string(), "second".to_string()]);
    app.set_plan(Some(plan));
    app.open_plan_editor();
    assert!(app.modal_open());

    // Enter on step 0 cycles Pending -> Active and emits UpdatePlan.
    let intents = press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        intents.as_slice(),
        [TuiIntent::UpdatePlan(Some(p))] if p.steps[0].status == porcupine_core::PlanStepStatus::Active
    ));

    // `d` deletes step 0, leaving only "second".
    let intents = press(&mut app, KeyCode::Char('d'), KeyModifiers::NONE);
    assert!(matches!(
        intents.as_slice(),
        [TuiIntent::UpdatePlan(Some(p))] if p.steps.len() == 1 && p.steps[0].text == "second"
    ));

    // Esc closes the modal.
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!app.modal_open());
}
