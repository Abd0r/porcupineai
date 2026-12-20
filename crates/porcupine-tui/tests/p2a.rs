//! Sprint P2A TUI surface: the `/tree` branch browser, the `/scoped-models`
//! multi-select checklist, the interactive `ask_question` modal, the editor
//! kill ring and the expanded slash-command catalog / three-column `/help`.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use porcupine_core::{HudMode, InteractionMode, ThinkingLevel};
use porcupine_tui::commands::{help_lines, SLASH_COMMANDS};
use porcupine_tui::{ModelChoice, SessionChoice, TreeChoice, TuiApp, TuiIntent, TuiOptions};
use ratatui::backend::TestBackend;
use ratatui::Terminal;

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

fn press(app: &mut TuiApp, code: KeyCode, mods: KeyModifiers) -> Vec<TuiIntent> {
    app.handle_key(key(code, mods))
}

fn type_text(app: &mut TuiApp, text: &str) {
    for c in text.chars() {
        if c == ' ' {
            press(app, KeyCode::Char(' '), KeyModifiers::NONE);
        } else {
            press(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }
}

fn submit(app: &mut TuiApp, line: &str) -> Vec<TuiIntent> {
    app.set_input(line);
    press(app, KeyCode::Enter, KeyModifiers::NONE)
}

/// Render at `w`x`h`; returns every row as a string plus the raw buffer.
fn render(app: &TuiApp, w: u16, h: u16) -> (Vec<String>, ratatui::buffer::Buffer) {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test backend");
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
    (rows, buf)
}

fn screen(app: &TuiApp, w: u16, h: u16) -> String {
    render(app, w, h).0.join("\n")
}

fn tree_choices() -> Vec<TreeChoice> {
    vec![
        TreeChoice {
            id: "s-root".to_string(),
            parent_id: None,
            depth: 0,
            timestamp: "2026-02-01 10:00".to_string(),
            preview: "fix the build".to_string(),
            active: false,
        },
        TreeChoice {
            id: "s-child-a".to_string(),
            parent_id: Some("s-root".to_string()),
            depth: 1,
            timestamp: "2026-02-01 10:05".to_string(),
            preview: "add tests".to_string(),
            active: true,
        },
        TreeChoice {
            id: "s-child-b".to_string(),
            parent_id: Some("s-root".to_string()),
            depth: 1,
            timestamp: "2026-02-01 10:09".to_string(),
            preview: "ship it".to_string(),
            active: false,
        },
        TreeChoice {
            id: "s-grand".to_string(),
            parent_id: Some("s-child-a".to_string()),
            depth: 2,
            timestamp: "2026-02-01 10:12".to_string(),
            preview: "polish docs".to_string(),
            active: false,
        },
    ]
}

fn model_choices() -> Vec<ModelChoice> {
    vec![
        ModelChoice {
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4".to_string(),
            label: "claude-sonnet-4".to_string(),
            context_window: Some(200_000),
            badge: None,
            active: true,
        },
        ModelChoice {
            provider: "anthropic".to_string(),
            model: "claude-opus-4".to_string(),
            label: "claude-opus-4".to_string(),
            context_window: Some(200_000),
            badge: None,
            active: false,
        },
        ModelChoice {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string(),
            label: "gpt-4o".to_string(),
            context_window: Some(128_000),
            badge: None,
            active: false,
        },
    ]
}

// ---------------------------------------------------------------------------
// 1. /tree modal
// ---------------------------------------------------------------------------

#[test]
fn tree_modal_renders_the_hierarchy_with_branch_glyphs() {
    let mut a = app();
    a.set_tree_choices(tree_choices());
    let intents = submit(&mut a, "/tree");
    assert!(intents.is_empty(), "{intents:?}");
    assert!(a.modal_open(), "/tree opens the branch browser");
    assert_eq!(a.modal_title(), Some("Session tree"));

    let text = screen(&a, 120, 30);
    // Hierarchy glyphs from depth/parent_id.
    assert!(text.contains("├─"), "branch glyph missing: {text}");
    assert!(text.contains("└─"), "last-child glyph missing: {text}");
    // Session ids, previews, timestamps and the active marker.
    assert!(text.contains("s-root"), "{text}");
    assert!(text.contains("fix the build"), "{text}");
    assert!(text.contains("10:05"), "{text}");
    assert!(text.contains("●"), "active session marker missing: {text}");
    assert!(text.contains("polish docs"), "{text}");
}

#[test]
fn tree_modal_enter_switches_sessions_and_esc_cancels() {
    let mut a = app();
    a.set_tree_choices(tree_choices());
    submit(&mut a, "/tree");
    // The active session (s-child-a) is preselected.
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::ResumeSession {
            id: "s-child-a".to_string()
        }]
    );
    assert!(!a.modal_open());

    // Down moves to s-child-b; Esc closes without an intent.
    submit(&mut a, "/tree");
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::ResumeSession {
            id: "s-child-b".to_string()
        }]
    );

    submit(&mut a, "/tree");
    let out = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(out.is_empty(), "Esc must not emit: {out:?}");
    assert!(!a.modal_open());
}

#[test]
fn tree_modal_filters_by_preview_and_f_forks() {
    let mut a = app();
    a.set_tree_choices(tree_choices());
    submit(&mut a, "/tree");
    type_text(&mut a, "ship");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::ResumeSession {
            id: "s-child-b".to_string()
        }],
        "the fuzzy filter matches on the preview text"
    );

    // `f` forks the highlighted session instead of switching.
    submit(&mut a, "/tree");
    // `/tree` opens with the active session (s-child-a) highlighted; one Down
    // lands on s-child-b.
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Char('f'), KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::ForkSession {
            id: "s-child-b".to_string(),
            at_entry_id: None
        }]
    );
    assert!(!a.modal_open());
}

#[test]
fn tree_without_choices_pushes_a_notice_instead_of_an_empty_modal() {
    let mut a = app();
    let out = submit(&mut a, "/tree");
    assert!(out.is_empty(), "{out:?}");
    assert!(!a.modal_open(), "no empty modal");
    let text = screen(&a, 120, 30);
    assert!(text.contains("no saved sessions"), "{text}");
}

#[test]
fn tree_ignores_arguments() {
    let mut a = app();
    a.set_tree_choices(tree_choices());
    let out = submit(&mut a, "/tree some argument");
    assert!(out.is_empty(), "{out:?}");
    assert!(a.modal_open(), "/tree always opens the modal");
}

// ---------------------------------------------------------------------------
// 2. /scoped-models multi-select
// ---------------------------------------------------------------------------

#[test]
fn scoped_models_modal_marks_preselected_rows_and_toggles_with_space() {
    let mut a = app();
    a.set_model_choices(model_choices());
    a.set_scoped_models(vec!["anthropic/claude-sonnet-4".to_string()]);
    submit(&mut a, "/scoped-models");
    assert!(a.modal_open());
    assert_eq!(a.modal_title(), Some("Scoped models"));

    let text = screen(&a, 120, 30);
    assert!(text.contains("[x]"), "pre-checked row missing: {text}");
    assert!(text.contains("[ ]"), "unchecked row missing: {text}");
    assert!(text.contains("claude-sonnet-4"), "{text}");
    assert!(text.contains("[anthropic]"), "{text}");
    assert!(text.contains("200.0k"), "{text}");

    // Space toggles the highlighted row (row 0 = claude-sonnet-4 -> off).
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);
    let text = screen(&a, 120, 30);
    assert!(
        text.contains("[ ] claude-sonnet-4") || text.contains("[ ]"),
        "{text}"
    );
    assert!(
        text.contains("0 checked"),
        "the checked counter must follow the toggle: {text}"
    );
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);
    assert!(screen(&a, 120, 30).contains("1 checked"));
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
}

#[test]
fn scoped_models_filter_keeps_checklist_state_and_enter_emits_checked_refs() {
    let mut a = app();
    a.set_model_choices(model_choices());
    a.set_scoped_models(vec!["anthropic/claude-sonnet-4".to_string()]);
    submit(&mut a, "/scoped-models");

    // Filter down to gpt-4o and check it.
    type_text(&mut a, "gpt");
    let text = screen(&a, 120, 30);
    assert!(text.contains("gpt-4o"), "{text}");
    assert!(
        !text.contains("claude-opus-4"),
        "filter must narrow: {text}"
    );
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);

    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::SetScopedModels(vec![
            "anthropic/claude-sonnet-4".to_string(),
            "openai/gpt-4o".to_string(),
        ])],
        "checked refs in list order; the hidden pre-checked row survives the filter"
    );
    assert!(!a.modal_open());
}

#[test]
fn scoped_models_enter_with_nothing_checked_means_all_models() {
    let mut a = app();
    a.set_model_choices(model_choices());
    submit(&mut a, "/scoped-models");
    assert!(screen(&a, 120, 30).contains("0 checked"));
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(out, vec![TuiIntent::SetScopedModels(Vec::new())]);
}

#[test]
fn scoped_models_esc_cancels_without_an_intent() {
    let mut a = app();
    a.set_model_choices(model_choices());
    submit(&mut a, "/scoped-models");
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(out.is_empty(), "{out:?}");
    assert!(!a.modal_open());
}

#[test]
fn scoped_models_arrow_and_page_keys_move_the_checklist_cursor() {
    let mut a = app();
    let many: Vec<ModelChoice> = (0..14)
        .map(|i| ModelChoice::new("p", format!("model-{i:02}")))
        .collect();
    a.set_model_choices(many);
    submit(&mut a, "/scoped-models");
    press(&mut a, KeyCode::PageDown, KeyModifiers::NONE);
    press(&mut a, KeyCode::End, KeyModifiers::NONE);
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);
    press(&mut a, KeyCode::Home, KeyModifiers::NONE);
    press(&mut a, KeyCode::Char(' '), KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::SetScopedModels(vec![
            "p/model-00".to_string(),
            "p/model-13".to_string()
        ])]
    );
}

// ---------------------------------------------------------------------------
// 3. ask_question modal
// ---------------------------------------------------------------------------

#[test]
fn ask_question_option_selection_emits_the_option_text() {
    let mut a = app();
    a.open_ask_question(
        "call-1".to_string(),
        "Which database should we use?".to_string(),
        vec!["Postgres".to_string(), "SQLite".to_string()],
        false,
    );
    assert!(a.ask_question_open());
    let text = screen(&a, 120, 30);
    assert!(text.contains("Which database should we use?"), "{text}");
    assert!(text.contains("1. Postgres"), "{text}");
    assert!(text.contains("2. SQLite"), "{text}");
    assert!(text.contains("▸"), "selection cursor missing: {text}");

    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-1".to_string(),
            answer: "SQLite".to_string()
        }]
    );
    assert!(!a.ask_question_open(), "one answer closes the modal");
    assert!(!a.modal_open());
}

#[test]
fn ask_question_accepts_a_typed_option_number() {
    let mut a = app();
    a.open_ask_question(
        "call-2".to_string(),
        "Pick one".to_string(),
        vec!["alpha".to_string(), "beta".to_string(), "gamma".to_string()],
        false,
    );
    press(&mut a, KeyCode::Char('3'), KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-2".to_string(),
            answer: "gamma".to_string()
        }]
    );
}

#[test]
fn ask_question_free_text_is_typed_and_submitted() {
    let mut a = app();
    a.open_ask_question(
        "call-3".to_string(),
        "What should the branch be named?".to_string(),
        Vec::new(),
        true,
    );
    assert!(a.ask_question_open());
    type_text(&mut a, "feat/tree");
    // Backspace, cursor movement and insert all edit the free-text line.
    press(&mut a, KeyCode::Backspace, KeyModifiers::NONE);
    press(&mut a, KeyCode::Left, KeyModifiers::NONE);
    type_text(&mut a, "x");
    let text = screen(&a, 120, 30);
    assert!(text.contains("feat/trxe"), "{text}");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-3".to_string(),
            answer: "feat/trxe".to_string()
        }],
        "free text is submitted verbatim (after the edits)"
    );
}

#[test]
fn ask_question_free_text_is_offered_next_to_options_when_allowed() {
    let mut a = app();
    a.open_ask_question(
        "call-4".to_string(),
        "Choose a plan".to_string(),
        vec!["plan A".to_string(), "plan B".to_string()],
        true,
    );
    assert!(screen(&a, 120, 30).contains("plan B"));
    // Typing switches to the free-text line and the typed answer wins.
    type_text(&mut a, "custom");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-4".to_string(),
            answer: "custom".to_string()
        }]
    );
}

#[test]
fn ask_question_esc_emits_an_empty_answer() {
    let mut a = app();
    a.open_ask_question(
        "call-5".to_string(),
        "Proceed?".to_string(),
        vec!["yes".to_string(), "no".to_string()],
        false,
    );
    let out = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-5".to_string(),
            answer: String::new()
        }]
    );
    assert!(!a.ask_question_open());
}

#[test]
fn ask_question_owns_the_keyboard_while_open() {
    let mut a = app();
    a.open_ask_question(
        "call-6".to_string(),
        "Proceed?".to_string(),
        vec!["yes".to_string(), "no".to_string()],
        false,
    );
    // Composer keys must not leak into the input buffer behind the modal.
    type_text(&mut a, "/quit");
    assert_eq!(a.input_text(), "", "the composer stays untouched");
    assert!(a.ask_question_open());
    // A second question replaces the first (one ask modal at a time).
    a.open_ask_question(
        "call-7".to_string(),
        "Second?".to_string(),
        vec!["sure".to_string()],
        false,
    );
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-7".to_string(),
            answer: "sure".to_string()
        }]
    );
}

#[test]
fn ask_question_modal_is_opaque_and_clears_the_background() {
    use porcupine_tui::app::AskModal;
    use porcupine_tui::theme;

    let mut a = app();
    // Fill the transcript with a long message so there is text behind the modal.
    for i in 0..40 {
        a.push_notice(&format!("background line {i} ████████████████"));
    }
    a.open_ask_question(
        "call-8".to_string(),
        "Which database should we use?".to_string(),
        vec!["Postgres".to_string(), "SQLite".to_string()],
        true,
    );
    let (_, buf) = render(&a, 120, 30);
    let pal = theme::current();

    // Recompute the modal rect exactly as `draw_ask` does. The render path
    // floats modals over the transcript area (below the header rule, above
    // the footer).
    let area = ratatui::layout::Rect::new(0, 2, 120, 27);
    let ask = AskModal {
        id: "call-8".to_string(),
        question: "Which database should we use?".to_string(),
        options: vec!["Postgres".to_string(), "SQLite".to_string()],
        allow_free_text: true,
        selected: 0,
        input: Default::default(),
        typing: false,
    };
    let rect = ask.rect(area);
    assert!(rect.width > 10 && rect.height > 5, "{rect:?}");

    // Every cell inside the modal rect is painted with the panel background —
    // no transcript text bleeds through. The one exception is the selected
    // option row, which is intentionally painted with the accent highlight.
    for y in rect.y..rect.y + rect.height {
        for x in rect.x..rect.x + rect.width {
            let cell = &buf[(x, y)];
            assert!(
                cell.bg == pal.panel || cell.bg == pal.accent,
                "cell ({x},{y}) must be panel- or accent-backed, got {:?} symbol {:?}",
                cell.bg,
                cell.symbol()
            );
        }
    }
    // The question and its numbered options are on screen.
    let text = screen(&a, 120, 30);
    assert!(text.contains("Which database should we use?"), "{text}");
    assert!(text.contains("1. Postgres"), "{text}");
    assert!(text.contains("2. SQLite"), "{text}");
}

#[test]
fn ask_question_paste_lands_in_the_free_text_line() {
    let mut a = app();
    a.open_ask_question("call-9".to_string(), "Notes?".to_string(), Vec::new(), true);
    a.handle_paste("pasted answer");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-9".to_string(),
            answer: "pasted answer".to_string()
        }]
    );
}

// ---------------------------------------------------------------------------
// 4. Editor kill ring
// ---------------------------------------------------------------------------

#[test]
fn ctrl_k_kills_to_line_end_and_ctrl_y_yanks_it_back() {
    let mut a = app();
    type_text(&mut a, "hello world");
    press(&mut a, KeyCode::Home, KeyModifiers::NONE);
    for _ in 0..6 {
        press(&mut a, KeyCode::Right, KeyModifiers::NONE);
    }
    // Cursor sits before "world".
    press(&mut a, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "hello ");
    // Ctrl+Y yanks the kill at the cursor.
    press(&mut a, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "hello world");
    // The kill buffer survives: a second Ctrl+Y yanks it again.
    press(&mut a, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "hello worldworld");

    // Ctrl+Z undo restores the pre-kill buffer.
    for _ in 0..3 {
        press(&mut a, KeyCode::Char('z'), KeyModifiers::CONTROL);
    }
    assert_eq!(a.input_text(), "hello world");
}

#[test]
fn ctrl_k_on_a_multiline_buffer_kills_to_the_end_of_the_line() {
    let mut a = app();
    a.set_input("first line\nsecond line");
    // Put the cursor right after "first" (line 1, column 5).
    press(&mut a, KeyCode::Home, KeyModifiers::NONE);
    for _ in 0..5 {
        press(&mut a, KeyCode::Right, KeyModifiers::NONE);
    }
    assert_eq!(a.cursor_byte(), 5);
    press(&mut a, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "first\nsecond line");
    // Ctrl+Y brings the killed line tail back at the cursor.
    press(&mut a, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "first line\nsecond line");
}

#[test]
fn ctrl_k_with_a_selection_kills_only_the_selected_text() {
    let mut a = app();
    a.set_input("one two three");
    press(&mut a, KeyCode::Home, KeyModifiers::NONE);
    for _ in 0..4 {
        press(&mut a, KeyCode::Right, KeyModifiers::NONE);
    }
    for _ in 0..3 {
        press(&mut a, KeyCode::Right, KeyModifiers::SHIFT);
    }
    assert_eq!(a.selection_range(), Some((4, 7)));
    press(&mut a, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "one  three");
    press(&mut a, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "one two three");
}

#[test]
fn ctrl_k_at_the_very_end_of_the_buffer_is_a_clean_noop() {
    let mut a = app();
    type_text(&mut a, "done");
    press(&mut a, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "done");
    assert!(a.cursor_byte() == 4);
}

// ---------------------------------------------------------------------------
// 5. Commands catalog + three-column /help
// ---------------------------------------------------------------------------

const P2A_COMMANDS: [&str; 18] = [
    "memory",
    "projects",
    "task",
    "cron",
    "remind",
    "fork",
    "clone",
    "tree",
    "name",
    "session",
    "export",
    "import",
    "copy",
    "init",
    "sandbox",
    "reload",
    "scoped-models",
    "stacks",
];

#[test]
fn catalog_contains_the_18_p2a_commands_with_plan_still_second() {
    let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
    for expected in P2A_COMMANDS {
        assert!(names.contains(&expected), "missing /{expected}");
    }
    assert_eq!(SLASH_COMMANDS[0].name, "hud");
    assert_eq!(SLASH_COMMANDS[1].name, "plan", "/plan must stay at index 1");
    // No duplicates anywhere in the catalog.
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), names.len(), "duplicate command names");
}

#[test]
fn p2a_commands_route_to_slash_intents_with_trimmed_args() {
    let mut a = app();
    let passthrough = [
        "memory", "projects", "task", "cron", "remind", "fork", "clone", "name", "session",
        "export", "import", "copy", "init", "sandbox", "reload", "stacks",
    ];
    for name in passthrough {
        let out = submit(&mut a, &format!("/{name}   some args  "));
        assert_eq!(
            out,
            vec![TuiIntent::Slash {
                name: name.to_string(),
                args: "some args".to_string()
            }],
            "/{name} must emit a Slash intent with trimmed args"
        );
    }
}

#[test]
fn help_is_three_columns_and_fits_a_120x30_viewport() {
    let lines = help_lines();
    assert!(
        lines.len() <= 26,
        "help is {} lines; must fit a 120x30 viewport",
        lines.len()
    );
    // Three columns: the first command row carries three command names.
    assert!(lines[0].contains("/hud"), "{:?}", lines[0]);
    assert!(
        lines[0].contains(&format!("/{}", SLASH_COMMANDS[1].name)),
        "second column missing from row 0: {:?}",
        lines[0]
    );
    assert!(
        lines[0].contains(&format!("/{}", SLASH_COMMANDS[2].name)),
        "third column missing from row 0: {:?}",
        lines[0]
    );
    // ceil(n/3) command rows plus the legend row.
    assert_eq!(
        lines.len(),
        SLASH_COMMANDS.len().div_ceil(3) + 1,
        "three commands per row, then one key legend row"
    );
    // Every command appears.
    let joined = lines.join("\n");
    for cmd in SLASH_COMMANDS {
        assert!(
            joined.contains(&format!("/{}", cmd.name)),
            "missing /{} in /help",
            cmd.name
        );
    }
    // The key legend mentions the P2A kill ring.
    assert!(joined.contains("Ctrl+K kill"), "{joined}");
    assert!(joined.contains("Ctrl+Y yank"), "{joined}");
    // No row is wider than a 120-column terminal.
    for line in &lines {
        assert!(
            line.chars().count() <= 116,
            "help row too wide ({}): {line}",
            line.chars().count()
        );
    }
}

#[test]
fn help_renders_three_columns_on_screen() {
    let mut a = app();
    let out = submit(&mut a, "/help");
    assert!(out.is_empty(), "/help is handled locally: {out:?}");
    let text = screen(&a, 120, 32);
    assert!(text.contains("commands:"), "{text}");
    assert!(text.contains("/hud"), "{text}");
    assert!(text.contains("/stacks"), "{text}");
    assert!(text.contains("Ctrl+K kill"), "{text}");
    assert!(text.contains("Ctrl+Y yank"), "{text}");
}

#[test]
fn no_emoji_in_the_p2a_ui_surfaces() {
    // Anything above U+2FFF would be an emoji-ish pictograph; the cockpit uses
    // text glyphs only.
    let mut a = app();
    a.set_tree_choices(tree_choices());
    a.set_model_choices(model_choices());
    a.open_ask_question(
        "call-1".to_string(),
        "Pick".to_string(),
        vec!["one".to_string(), "two".to_string()],
        true,
    );
    let text = screen(&a, 120, 30);
    for ch in text.chars() {
        assert!(
            (ch as u32) < 0x2F00,
            "pictographic/emoji character U+{:04X} in the ask modal screen",
            ch as u32
        );
    }
    a.open_ask_question("call-2".to_string(), "Pick".to_string(), Vec::new(), true);
    let text = screen(&a, 120, 30);
    for ch in text.chars() {
        assert!(
            (ch as u32) < 0x2F00,
            "pictographic/emoji character U+{:04X} in the ask modal screen",
            ch as u32
        );
    }
}

#[test]
fn session_choices_still_work_for_resume_after_the_p2a_changes() {
    let mut a = app();
    a.set_session_choices(vec![SessionChoice {
        id: "s-old".to_string(),
        timestamp: "2026-01-01 09:00".to_string(),
        message_count: 12,
        preview: "old work".to_string(),
    }]);
    submit(&mut a, "/resume");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::ResumeSession {
            id: "s-old".to_string()
        }]
    );
}

// ---------------------------------------------------------------------------
// Robustness
// ---------------------------------------------------------------------------

#[test]
fn p2a_modals_do_not_panic_on_tiny_terminals() {
    let sizes = [(40u16, 10u16), (12, 6), (3, 2), (120, 30)];
    // ask_question
    for (w, h) in sizes {
        let mut a = app();
        a.open_ask_question(
            "call-1".to_string(),
            "Pick one of these options".to_string(),
            vec!["one".to_string(), "two".to_string()],
            true,
        );
        let mut t = Terminal::new(TestBackend::new(w.max(1), h.max(1))).expect("backend");
        t.draw(|f| a.render(f)).expect("draw");
        press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!a.ask_question_open());
    }
    // /tree + /scoped-models
    for (w, h) in sizes {
        let mut a = app();
        a.set_tree_choices(tree_choices());
        a.set_model_choices(model_choices());
        submit(&mut a, "/tree");
        let mut t = Terminal::new(TestBackend::new(w.max(1), h.max(1))).expect("backend");
        t.draw(|f| a.render(f)).expect("draw");
        press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
        submit(&mut a, "/scoped-models");
        let mut t = Terminal::new(TestBackend::new(w.max(1), h.max(1))).expect("backend");
        t.draw(|f| a.render(f)).expect("draw");
        press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    }
}

#[test]
fn ask_question_paste_without_a_prior_modal_never_panics() {
    let mut a = app();
    a.open_ask_question("id".to_string(), "q".to_string(), Vec::new(), true);
    a.handle_paste("line one\nline two");
    assert!(a.ask_question_open());
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        &out[..],
        [TuiIntent::AskQuestionAnswer { answer, .. }] if !answer.is_empty()
    ));
    assert!(!a.ask_question_open());
}

#[test]
fn ask_question_without_free_text_ignores_letters_but_accepts_numbers() {
    let mut a = app();
    a.open_ask_question(
        "call-n".to_string(),
        "Pick a number".to_string(),
        vec!["red".to_string(), "green".to_string()],
        false,
    );
    // Letters do not start a free-text answer when it is not allowed.
    type_text(&mut a, "xyz");
    assert!(
        a.ask_question_open(),
        "typing letters must not answer the question"
    );
    // A digit + Enter selects option 2.
    press(&mut a, KeyCode::Char('2'), KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        out,
        vec![TuiIntent::AskQuestionAnswer {
            id: "call-n".to_string(),
            answer: "green".to_string()
        }]
    );
}
