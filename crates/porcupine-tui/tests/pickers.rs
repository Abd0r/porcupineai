//! Integration tests for the modal pickers (`/theme`, `/model`, `/thinking`,
//! `/resume`, `/login`), the modal key routing and bracketed paste.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use porcupine_core::{HudMode, InteractionMode, ThinkingLevel};
use porcupine_tui::{
    LoginMethod, ModelChoice, ProviderChoice, SessionChoice, TuiApp, TuiIntent, TuiOptions,
};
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

/// Render at `w`x`h` and join every row (trimmed) into one string.
fn screen(app: &TuiApp, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("test backend");
    terminal.draw(|f| app.render(f)).expect("draw");
    let buf = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..h {
        for x in 0..w {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn submit(app: &mut TuiApp, line: &str) -> Vec<TuiIntent> {
    app.set_input(line);
    press(app, KeyCode::Enter, KeyModifiers::NONE)
}

// ---------------------------------------------------------------------------
// Modal routing
// ---------------------------------------------------------------------------

#[test]
fn modal_owns_the_keyboard_until_it_closes() {
    let mut a = app();
    let intents = submit(&mut a, "/theme");
    assert!(intents.is_empty(), "{intents:?}");
    assert!(a.modal_open());
    // Typing filters the picker instead of touching the composer.
    type_text(&mut a, "synth");
    assert_eq!(a.input_text(), "", "composer untouched while modal is open");
    // Esc closes the modal and the editor works again.
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!a.modal_open());
    let restore = porcupine_tui::theme::current().name.to_string();
    type_text(&mut a, "hi");
    assert_eq!(a.input_text(), "hi");
    porcupine_tui::theme::set_theme(&restore);
}

#[test]
fn modal_renders_centered_over_the_transcript() {
    let mut a = app();
    a.set_model_choices(vec![
        ModelChoice {
            provider: "anthropic".to_string(),
            model: "claude-sonnet-4".to_string(),
            label: "claude-sonnet-4".to_string(),
            context_window: Some(200_000),
            badge: Some("fast".to_string()),
            active: true,
        },
        ModelChoice::new("openai", "gpt-4o"),
    ]);
    a.set_input("/model");
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("Model"), "modal title:\n{shot}");
    assert!(shot.contains("claude-sonnet-4"), "{shot}");
    assert!(shot.contains("200.0k"), "context window detail:\n{shot}");
    assert!(shot.contains("[anthropic]"), "provider badge:\n{shot}");
    assert!(shot.contains('●'), "active marker:\n{shot}");
    // Still fits a narrow terminal without panicking.
    let narrow = screen(&a, 60, 18);
    assert!(narrow.contains("Model"), "{narrow}");
}

// ---------------------------------------------------------------------------
// /theme
// ---------------------------------------------------------------------------

use std::sync::Mutex;

static THEME_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn theme_picker_previews_live_and_reverts_on_esc() {
    let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    porcupine_tui::theme::set_theme("ember-neon");
    let start = porcupine_tui::theme::current().name.to_string();
    let mut a = app();
    submit(&mut a, "/theme");
    assert!(a.modal_open());
    // The first row is the currently active theme, so arrowing down previews
    // the next one live.
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let previewed = porcupine_tui::theme::current().name.to_string();
    assert_ne!(
        previewed, start,
        "arrowing must preview the next theme live"
    );
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let previewed2 = porcupine_tui::theme::current().name.to_string();
    assert_ne!(previewed2, previewed);
    // Esc reverts to the theme that was active before the picker opened.
    let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(!a.modal_open());
    assert_eq!(porcupine_tui::theme::current().name, start);
}

#[test]
fn theme_picker_enter_emits_set_theme_and_applies_it() {
    let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    porcupine_tui::theme::set_theme("ember-neon");
    let start = porcupine_tui::theme::current().name.to_string();
    let mut a = app();
    submit(&mut a, "/theme");
    // Filter to a specific theme, then confirm.
    type_text(&mut a, "tokyo");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::SetTheme("tokyo-night".to_string())]
    );
    assert!(!a.modal_open());
    assert_eq!(porcupine_tui::theme::current().name, "tokyo-night");
    porcupine_tui::theme::set_theme(&start);
}

#[test]
fn theme_with_argument_switches_directly_and_intends_persistence() {
    let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    porcupine_tui::theme::set_theme("ember-neon");
    let start = "ember-neon";
    let mut a = app();
    let intents = submit(&mut a, "/theme nord-frost");
    assert_eq!(intents, vec![TuiIntent::SetTheme("nord-frost".to_string())]);
    assert!(!a.modal_open());
    assert_eq!(porcupine_tui::theme::current().name, "nord-frost");
    porcupine_tui::theme::set_theme(start);
}

#[test]
fn theme_picker_lists_every_builtin_theme() {
    let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut a = app();
    submit(&mut a, "/theme");
    let shot = screen(&a, 120, 30);
    for name in porcupine_tui::theme::theme_names() {
        assert!(
            shot.contains(name),
            "missing theme {name} in picker:\n{shot}"
        );
    }
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
}

// ---------------------------------------------------------------------------
// /model
// ---------------------------------------------------------------------------

fn model_app() -> TuiApp {
    let mut a = app();
    a.set_model_choices(vec![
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
    ]);
    a
}

#[test]
fn model_picker_filters_by_fuzzy_and_emits_set_model() {
    let mut a = model_app();
    submit(&mut a, "/model");
    assert!(a.modal_open());
    type_text(&mut a, "opus");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::SetModel {
            provider: "anthropic".to_string(),
            model: "claude-opus-4".to_string()
        }]
    );
    assert!(!a.modal_open());
}

#[test]
fn model_picker_arrow_navigation_selects_the_next_row() {
    let mut a = model_app();
    submit(&mut a, "/model");
    // The active model is highlighted first; one Down lands on claude-opus-4.
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::SetModel {
            provider: "anthropic".to_string(),
            model: "claude-opus-4".to_string()
        }]
    );
}

#[test]
fn model_picker_esc_closes_without_intent() {
    let mut a = model_app();
    submit(&mut a, "/model");
    let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(!a.modal_open());
}

#[test]
fn model_with_argument_keeps_the_slash_intent() {
    let mut a = model_app();
    let intents = submit(&mut a, "/model gpt-4o high");
    assert_eq!(
        intents,
        vec![TuiIntent::Slash {
            name: "model".to_string(),
            args: "gpt-4o high".to_string()
        }]
    );
    assert!(!a.modal_open());
}

// ---------------------------------------------------------------------------
// /thinking
// ---------------------------------------------------------------------------

#[test]
fn thinking_picker_emits_set_thinking_for_every_level() {
    let mut a = app();
    a.set_thinking_level("medium");
    submit(&mut a, "/thinking");
    assert!(a.modal_open());
    let shot = screen(&a, 120, 30);
    for level in porcupine_tui::THINKING_LEVELS {
        assert!(shot.contains(level), "missing {level}:\n{shot}");
    }
    // The active level (medium) is pre-highlighted; Down -> high.
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(intents, vec![TuiIntent::SetThinking("high".to_string())]);
    assert!(!a.modal_open());
}

#[test]
fn thinking_argument_emits_set_thinking_directly() {
    let mut a = app();
    let intents = submit(&mut a, "/thinking xhigh");
    assert_eq!(intents, vec![TuiIntent::SetThinking("xhigh".to_string())]);
}

// ---------------------------------------------------------------------------
// /resume
// ---------------------------------------------------------------------------

#[test]
fn resume_picker_emits_resume_session_with_the_chosen_id() {
    let mut a = app();
    a.set_session_choices(vec![
        SessionChoice {
            id: "a1b2c3d4e5f6".to_string(),
            timestamp: "2026-04-01 09:12".to_string(),
            message_count: 12,
            preview: "refactor the plan renderer".to_string(),
        },
        SessionChoice {
            id: "deadbeef1234".to_string(),
            timestamp: "2026-04-02 18:40".to_string(),
            message_count: 3,
            preview: "fix the OSC 11 margin fill".to_string(),
        },
    ]);
    submit(&mut a, "/resume");
    assert!(a.modal_open());
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("a1b2c3d4"), "{shot}");
    assert!(shot.contains("12 msg"), "{shot}");
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::ResumeSession {
            id: "deadbeef1234".to_string()
        }]
    );
    assert!(!a.modal_open());
}

#[test]
fn resume_picker_filters_by_preview_text() {
    let mut a = app();
    a.set_session_choices(vec![
        SessionChoice {
            id: "aaa111".to_string(),
            timestamp: "t1".to_string(),
            message_count: 1,
            preview: "alpha task".to_string(),
        },
        SessionChoice {
            id: "bbb222".to_string(),
            timestamp: "t2".to_string(),
            message_count: 2,
            preview: "omega task".to_string(),
        },
    ]);
    submit(&mut a, "/resume");
    type_text(&mut a, "omega");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::ResumeSession {
            id: "bbb222".to_string()
        }]
    );
}

#[test]
fn resume_with_argument_emits_resume_session_directly() {
    let mut a = app();
    let intents = submit(&mut a, "/resume s-42");
    assert_eq!(
        intents,
        vec![TuiIntent::ResumeSession {
            id: "s-42".to_string()
        }]
    );
}

// ---------------------------------------------------------------------------
// /login
// ---------------------------------------------------------------------------

fn login_app() -> TuiApp {
    let mut a = app();
    a.set_login_choices(vec![
        ProviderChoice {
            provider: "anthropic".to_string(),
            configured: true,
            source: "keychain".to_string(),
            supports_oauth: true,
        },
        ProviderChoice {
            provider: "deepseek".to_string(),
            configured: false,
            source: String::new(),
            supports_oauth: false,
        },
    ]);
    a
}

#[test]
fn login_picker_marks_configured_providers_and_their_methods() {
    let mut a = login_app();
    submit(&mut a, "/login");
    assert!(a.modal_open());
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("✓ anthropic"), "configured marker:\n{shot}");
    assert!(shot.contains("○ deepseek"), "unconfigured marker:\n{shot}");
    assert!(shot.contains("[OAuth/API key]"), "{shot}");
    assert!(shot.contains("[API key]"), "{shot}");
}

#[test]
fn login_oauth_path_emits_login_intent() {
    let mut a = login_app();
    submit(&mut a, "/login");
    // Enter on `anthropic` (first row) -> method picker.
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(a.modal_open());
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("OAuth"), "method picker:\n{shot}");
    // First method is OAuth: confirm it.
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Login {
            provider: "anthropic".to_string(),
            method: LoginMethod::OAuth
        }]
    );
    assert!(!a.modal_open());
}

#[test]
fn login_api_key_path_masks_input_and_emits_the_key() {
    let mut a = login_app();
    submit(&mut a, "/login");
    // `anthropic` -> method picker -> second row (Paste API key).
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty(), "should move to the masked field");
    assert!(a.modal_open());
    type_text(&mut a, "sk-secret");
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("••••"), "key must be masked:\n{shot}");
    assert!(
        !shot.contains("sk-secret"),
        "the raw key must never render:\n{shot}"
    );
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Login {
            provider: "anthropic".to_string(),
            method: LoginMethod::ApiKey {
                key: "sk-secret".to_string()
            }
        }]
    );
    assert!(!a.modal_open());
}

#[test]
fn login_for_a_provider_without_oauth_goes_straight_to_the_key_field() {
    let mut a = login_app();
    submit(&mut a, "/login");
    press(&mut a, KeyCode::Down, KeyModifiers::NONE); // deepseek
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(a.modal_open());
    type_text(&mut a, "dk-key");
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("••••"), "{shot}");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Login {
            provider: "deepseek".to_string(),
            method: LoginMethod::ApiKey {
                key: "dk-key".to_string()
            }
        }]
    );
}

#[test]
fn login_esc_backs_out_one_step_then_closes() {
    let mut a = login_app();
    submit(&mut a, "/login");
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE); // step 2: methods
    assert!(a.modal_open());
    // Esc from the method picker -> back to the provider list, still open.
    let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(
        a.modal_open(),
        "Esc steps back one level, not all the way out"
    );
    // Esc again closes.
    let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    assert!(!a.modal_open());
}

#[test]
fn login_esc_from_the_masked_field_steps_back_to_the_provider_list() {
    let mut a = login_app();
    submit(&mut a, "/login");
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE); // masked field
    type_text(&mut a, "abc");
    let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(intents.is_empty());
    // The provider list is showing again (step 1), not closed.
    assert!(a.modal_open());
    let shot = screen(&a, 120, 30);
    assert!(shot.contains("✓ anthropic"), "{shot}");
    // One more Esc closes the whole modal.
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!a.modal_open());
}

// ---------------------------------------------------------------------------
// New slash commands
// ---------------------------------------------------------------------------

#[test]
fn logout_and_mcp_route_to_slash_intents() {
    let mut a = app();
    let intents = submit(&mut a, "/logout anthropic");
    assert_eq!(
        intents,
        vec![TuiIntent::Slash {
            name: "logout".to_string(),
            args: "anthropic".to_string()
        }]
    );
    let intents = submit(&mut a, "/mcp");
    assert_eq!(
        intents,
        vec![TuiIntent::Slash {
            name: "mcp".to_string(),
            args: String::new()
        }]
    );
    let names: Vec<&str> = porcupine_tui::SLASH_COMMANDS
        .iter()
        .map(|c| c.name)
        .collect();
    for expected in ["logout", "mcp", "thinking"] {
        assert!(
            names.contains(&expected),
            "missing /{expected} in {names:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Bracketed paste
// ---------------------------------------------------------------------------

#[test]
fn paste_inserts_at_the_cursor() {
    let mut a = app();
    a.set_input("hello world");
    for _ in 0..5 {
        press(&mut a, KeyCode::Left, KeyModifiers::NONE);
    }
    assert_eq!(a.cursor_byte(), 6, "cursor sits after the space");
    a.handle_paste(", big");
    // The paste lands at the cursor, not at the end of the input.
    assert_eq!(a.input_text(), "hello , bigworld");
    assert_eq!(a.cursor_byte(), 11);
}

#[test]
fn paste_replaces_the_active_selection() {
    let mut a = app();
    a.set_input("abcdef");
    // Cmd+A selects everything.
    press(&mut a, KeyCode::Char('a'), KeyModifiers::SUPER);
    assert_eq!(a.selection_range(), Some((0, 6)));
    a.handle_paste("xyz");
    assert_eq!(a.input_text(), "xyz");
    assert_eq!(a.selection_range(), None);
    assert_eq!(a.cursor_byte(), 3);
}

#[test]
fn paste_normalizes_crlf_and_strips_control_characters() {
    let mut a = app();
    a.handle_paste("line1\r\nline2\rline3\x07");
    assert_eq!(a.input_text(), "line1\nline2\nline3");
}

#[test]
fn paste_is_undoable_as_one_step() {
    let mut a = app();
    a.set_input("base");
    a.handle_paste(" + pasted");
    assert_eq!(a.input_text(), "base + pasted");
    press(&mut a, KeyCode::Char('z'), KeyModifiers::CONTROL);
    assert_eq!(a.input_text(), "base");
}

#[test]
fn paste_goes_to_the_modal_mask_when_one_is_open() {
    let mut a = login_app();
    submit(&mut a, "/login");
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    press(&mut a, KeyCode::Enter, KeyModifiers::NONE); // masked field
    a.handle_paste("sk-pasted-key\r\n");
    assert_eq!(a.input_text(), "", "composer must stay untouched");
    let shot = screen(&a, 120, 30);
    assert!(!shot.contains("sk-pasted-key"), "{shot}");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::Login {
            provider: "anthropic".to_string(),
            method: LoginMethod::ApiKey {
                key: "sk-pasted-key".to_string()
            }
        }]
    );
}

#[test]
fn paste_filters_the_picker_query() {
    let mut a = model_app();
    submit(&mut a, "/model");
    a.handle_paste("gpt");
    let intents = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        intents,
        vec![TuiIntent::SetModel {
            provider: "openai".to_string(),
            model: "gpt-4o".to_string()
        }]
    );
}

// ---------------------------------------------------------------------------
// Geometry: narrow terminals, odd sizes, forbidden tokens
// ---------------------------------------------------------------------------

#[test]
fn every_modal_renders_within_the_terminal_without_panicking() {
    let mut a = model_app();
    a.set_login_choices(vec![
        ProviderChoice {
            provider: "anthropic".to_string(),
            configured: true,
            source: "keychain".to_string(),
            supports_oauth: true,
        },
        ProviderChoice {
            provider: "deepseek".to_string(),
            configured: false,
            source: String::new(),
            supports_oauth: false,
        },
    ]);
    a.set_session_choices(vec![SessionChoice {
        id: "abc123".to_string(),
        timestamp: "2026-04-01 09:12".to_string(),
        message_count: 9,
        preview: "a very long first prompt that will certainly need to be clipped".to_string(),
    }]);
    // Each command opens its picker; Esc closes it before the next one.
    for cmd in ["/theme", "/model", "/thinking", "/resume", "/login"] {
        let intents = submit(&mut a, cmd);
        // Opening a picker never emits a Submit/Slash intent.
        assert!(
            intents
                .iter()
                .all(|i| !matches!(i, TuiIntent::Submit(_) | TuiIntent::Slash { .. })),
            "{cmd} should not emit a submit on open: {intents:?}"
        );
        assert!(a.modal_open(), "{cmd} should open a picker");
        for (w, h) in [(120, 30), (104, 20), (80, 24), (60, 18), (44, 12), (24, 8)] {
            let shot = screen(&a, w, h);
            for line in shot.lines() {
                assert!(
                    line.chars().count() <= w as usize + 1,
                    "{cmd} at {w}x{h} rendered a line wider than the terminal: {line:?}"
                );
                for token in line.split(|c: char| !c.is_ascii_alphanumeric()) {
                    assert_ne!(
                        token.to_ascii_uppercase(),
                        "RUST",
                        "forbidden token in {cmd} modal at {w}x{h}: {line}"
                    );
                }
            }
        }
        // Esc closes (and for /theme, reverts the live preview — which also
        // emits nothing).
        for _ in 0..6 {
            let intents = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
            assert!(intents.is_empty(), "{cmd}: Esc emitted {intents:?}");
        }
        assert!(!a.modal_open(), "{cmd} should close after Esc");
    }
    porcupine_tui::theme::set_theme("ember-neon");
}

#[test]
fn modal_never_leaks_transcript_glyphs_through_the_panel() {
    let mut a = app();
    a.push_notice("XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX");
    a.set_session_choices(vec![SessionChoice {
        id: "abc123".to_string(),
        timestamp: "t".to_string(),
        message_count: 1,
        preview: "p".to_string(),
    }]);
    submit(&mut a, "/resume");
    let shot = screen(&a, 120, 30);
    let modal_rows: Vec<&str> = shot
        .lines()
        .filter(|l| l.contains('╭') || l.contains('│') || l.contains('╰'))
        .collect();
    assert!(!modal_rows.is_empty());
    // Inside the modal's box, every cell is either a modal glyph or blank —
    // the `XXXX…` transcript notice must not show through.
    let boxed: Vec<&str> = modal_rows
        .iter()
        .filter(|l| l.contains("Resume session") || l.contains("abc123"))
        .copied()
        .collect();
    assert!(!boxed.is_empty(), "modal rows missing:\n{shot}");
    for line in boxed {
        assert!(
            !line.contains("XXXX"),
            "transcript glyphs leaked through the modal: {line}"
        );
    }
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
}
