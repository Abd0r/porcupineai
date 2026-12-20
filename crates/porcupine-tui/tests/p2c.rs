//! Sprint P2C TUI surface:
//!
//! 1. inline terminal images (`images.rs` + transcript wiring),
//! 2. editor selection copy (`Cmd+C` / `Ctrl+Shift+C`) with the internal
//!    clipboard buffer,
//! 3. the 15 new slash commands and the three-column `/help` layout.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use porcupine_core::{HudMode, InteractionMode, Message, Role, ThinkingLevel};
use porcupine_tui::commands::{
    help_lines, HELP_COLUMNS, HELP_COLUMN_STOP, HELP_COLUMN_STOP_2, HELP_GUTTER, HELP_MAX_ROWS,
    HELP_MAX_WIDTH, HELP_NAME_WIDTH, HELP_ROW_WIDTH, SLASH_COMMANDS,
};
use porcupine_tui::images::{
    detect_protocol_from, placeholder, render_image, set_protocol_override, ImageProtocol,
};
use porcupine_tui::{TuiApp, TuiIntent, TuiOptions};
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

/// Every test builds the app through here: the system clipboard side effect is
/// disabled so no test ever overwrites the developer's clipboard.
fn app() -> TuiApp {
    let mut a = TuiApp::new(options());
    a.set_system_clipboard_enabled(false);
    a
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

fn submit(app: &mut TuiApp, line: &str) -> Vec<TuiIntent> {
    app.set_input(line);
    press(app, KeyCode::Enter, KeyModifiers::NONE)
}

fn unicode_width(s: &str) -> usize {
    ratatui::text::Span::raw(s).width()
}

fn render_rows(app: &TuiApp, w: u16, h: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).expect("backend");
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

// ---------------------------------------------------------------------------
// 1. Inline terminal images
// ---------------------------------------------------------------------------

fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: std::collections::HashMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    move |k: &str| map.get(k).cloned()
}

#[test]
fn protocol_detection_covers_kitty_wezterm_iterm_and_none() {
    assert_eq!(
        detect_protocol_from(&env(&[("KITTY_WINDOW_ID", "1"), ("TERM", "xterm-kitty")])),
        ImageProtocol::Kitty
    );
    assert_eq!(
        detect_protocol_from(&env(&[("TERM_PROGRAM", "WezTerm")])),
        ImageProtocol::Kitty
    );
    assert_eq!(
        detect_protocol_from(&env(&[("WEZTERM_EXECUTABLE", "/usr/bin/wezterm")])),
        ImageProtocol::Kitty
    );
    assert_eq!(
        detect_protocol_from(&env(&[("TERM", "xterm-kitty")])),
        ImageProtocol::Kitty
    );
    assert_eq!(
        detect_protocol_from(&env(&[("TERM_PROGRAM", "iTerm.app")])),
        ImageProtocol::Iterm2
    );
    assert_eq!(
        detect_protocol_from(&env(&[("LC_TERMINAL", "iTerm2")])),
        ImageProtocol::Iterm2
    );
    assert_eq!(
        detect_protocol_from(&env(&[("TERM", "xterm-256color")])),
        ImageProtocol::None
    );
    // tmux does not forward the graphics protocol reliably.
    assert_eq!(
        detect_protocol_from(&env(&[("KITTY_WINDOW_ID", "1"), ("TMUX", "/tmp/tmux")])),
        ImageProtocol::None
    );
}

#[test]
fn placeholder_and_fallback_carry_no_escape_codes() {
    assert_eq!(
        placeholder("image/png", 1024, 768, 2048),
        "[image: image/png · 1024x768 · 2048 bytes]"
    );
    let payload = porcupine_tui::images::base64_encode(b"1234567890");
    let lines = render_image(ImageProtocol::None, "image/png", &payload, 64, 32, 20, 10);
    assert_eq!(
        lines,
        vec!["[image: image/png · 64x32 · 10 bytes]".to_string()]
    );
    assert!(lines.iter().all(|l| !l.contains('\x1b')));
}

#[test]
fn kitty_apc_is_chunked_and_round_trips() {
    let data: Vec<u8> = (0..12 * 1024).map(|i| (i % 251) as u8).collect();
    let seq = porcupine_tui::images::kitty_apc(&data, 60, 20);
    let mut rest = seq.as_str();
    let mut payload = String::new();
    let mut chunks = 0usize;
    while !rest.is_empty() {
        assert!(rest.starts_with("\x1b_G"), "missing APC: {rest:?}");
        let end = rest.find("\x1b\\").expect("APC terminator");
        let body = &rest[2..end];
        let (control, chunk) = body.split_once(';').expect("control;payload");
        if chunks == 0 {
            assert!(control.contains("a=T"), "{control}");
            assert!(control.contains("f=100"), "{control}");
        }
        assert!(chunk.len() <= 4096, "chunk of {} base64 chars", chunk.len());
        payload.push_str(chunk);
        chunks += 1;
        rest = &rest[end + 2..];
    }
    assert!(chunks >= 2, "expected chunking for a 12 KiB payload");
    assert_eq!(
        porcupine_tui::images::base64_decode(&payload).as_deref(),
        Some(&data[..])
    );
}

#[test]
fn iterm2_osc_carries_dimensions_and_base64() {
    let seq = porcupine_tui::images::iterm2_osc(b"cuties", 30, 12, Some("shot.png"));
    assert!(seq.starts_with("\x1b]1337;File="), "{seq:?}");
    assert!(seq.ends_with('\x07'), "{seq:?}");
    assert!(seq.contains("width=30;"), "{seq}");
    assert!(seq.contains("height=12;"), "{seq}");
    assert!(seq.contains("inline=1"), "{seq}");
    assert!(
        seq.contains(&porcupine_tui::images::base64_encode(b"cuties")),
        "{seq}"
    );
}

/// Serialises the tests that mutate the process-wide image-protocol override.
fn protocol_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[test]
fn transcript_renders_an_image_placeholder_with_no_protocol() {
    let _guard = protocol_lock();
    set_protocol_override(Some(ImageProtocol::None));
    let mut a = app();
    let data = porcupine_tui::images::base64_encode(b"12345678");
    a.load_history(&[Message {
        role: Role::Assistant,
        content: vec![porcupine_core::ContentBlock::image("image/png", data)],
        created_at: None,
    }]);
    let rows = render_rows(&a, 120, 30).join("\n");
    assert!(rows.contains("[image: image/png"), "{rows}");
    assert!(rows.contains("8 bytes"), "{rows}");
    // The escape-free fallback must not leak control characters into the pane.
    assert!(!rows.contains('\x1b'), "raw escape leaked: {rows:?}");
    set_protocol_override(None);
}

#[test]
fn transcript_renders_kitty_apc_when_the_protocol_is_forced() {
    let _guard = protocol_lock();
    set_protocol_override(Some(ImageProtocol::Kitty));
    let mut a = app();
    let data = porcupine_tui::images::base64_encode(b"tinyimage");
    a.push_image("image/png", &data);
    let rows = render_rows(&a, 120, 12).join("\n");
    assert!(
        rows.contains("\x1b_Ga=T"),
        "Kitty APC marker missing from the transcript: {rows:?}"
    );
    set_protocol_override(None);
}

#[test]
fn placeholder_only_transcript_is_deterministic() {
    let _guard = protocol_lock();
    set_protocol_override(Some(ImageProtocol::None));
    let mut a = app();
    a.push_image("image/jpeg", &porcupine_tui::images::base64_encode(b"xy"));
    let once = render_rows(&a, 120, 20).join("\n");
    let twice = render_rows(&a, 120, 20).join("\n");
    assert_eq!(once, twice);
    assert!(once.contains("2 bytes"), "{once}");
    set_protocol_override(None);
}

// ---------------------------------------------------------------------------
// 2. Editor selection copy
// ---------------------------------------------------------------------------

#[test]
fn cmd_c_copies_the_selection_into_the_buffer() {
    let mut a = app();
    a.set_input("hello world");
    // Select the whole buffer: Cmd+A.
    press(&mut a, KeyCode::Char('a'), KeyModifiers::SUPER);
    assert!(a.selection_range().is_some(), "Cmd+A must select all");
    let out = press(&mut a, KeyCode::Char('c'), KeyModifiers::SUPER);
    assert!(out.is_empty(), "Cmd+C emits no intent: {out:?}");
    assert_eq!(a.clipboard_text(), Some("hello world"));
    let text = render_rows(&a, 120, 30).join("\n");
    assert!(
        text.contains("copied 11 chars (system clipboard unavailable; kept in buffer)"),
        "copy notice missing: {text}"
    );
    // The selection is preserved after copying.
    assert_eq!(a.selection_range(), Some((0, 11)));
    // The composer text is untouched.
    assert_eq!(a.input_text(), "hello world");
}

#[test]
fn ctrl_shift_c_copies_the_selection_without_clearing_the_composer() {
    let mut a = app();
    a.set_input("alpha beta");
    // Shift+Ctrl+A selects all, then Ctrl+Shift+C copies.
    press(
        &mut a,
        KeyCode::Char('a'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(a.selection_range().is_some());
    let out = press(
        &mut a,
        KeyCode::Char('C'),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    );
    assert!(out.is_empty(), "Ctrl+Shift+C emits no intent: {out:?}");
    assert_eq!(a.clipboard_text(), Some("alpha beta"));
    assert_eq!(a.input_text(), "alpha beta", "composer must be preserved");
    assert!(
        !a.input_text().contains('C'),
        "Ctrl+Shift+C must not insert a 'C': {:?}",
        a.input_text()
    );
}

#[test]
fn cmd_c_without_a_selection_is_a_noop() {
    let mut a = app();
    a.set_input("hello");
    let before = a.transcript_len();
    let out = press(&mut a, KeyCode::Char('c'), KeyModifiers::SUPER);
    assert!(out.is_empty());
    assert_eq!(a.clipboard_text(), None, "nothing to copy");
    assert_eq!(a.input_text(), "hello", "input must be untouched");
    assert_eq!(a.transcript_len(), before, "no notice without a selection");
}

#[test]
fn plain_typing_c_is_unaffected() {
    let mut a = app();
    press(&mut a, KeyCode::Char('c'), KeyModifiers::NONE);
    assert_eq!(a.input_text(), "c");
    assert_eq!(a.clipboard_text(), None);
}

#[test]
fn shift_arrow_selection_is_copied_with_cmd_c() {
    let mut a = app();
    a.set_input("abcdef");
    // Move to the end, then Shift+Left three times to select "def".
    press(&mut a, KeyCode::End, KeyModifiers::NONE);
    for _ in 0..3 {
        press(&mut a, KeyCode::Left, KeyModifiers::SHIFT);
    }
    assert_eq!(a.selection_range(), Some((3, 6)));
    press(&mut a, KeyCode::Char('c'), KeyModifiers::SUPER);
    assert_eq!(a.clipboard_text(), Some("def"));
    assert_eq!(a.selection_range(), Some((3, 6)), "selection preserved");
}

// ---------------------------------------------------------------------------
// 3. New slash commands + three-column /help
// ---------------------------------------------------------------------------

const P2C_COMMANDS: [&str; 15] = [
    "guide",
    "reasoning-show",
    "restart",
    "update",
    "changelog",
    "kill",
    "share",
    "extract-stack",
    "craft-stack",
    "learning",
    "email",
    "x",
    "voice",
    "bridges",
    "extensions",
];

#[test]
fn the_15_p2c_commands_are_in_the_catalog() {
    let names: Vec<&str> = SLASH_COMMANDS.iter().map(|c| c.name).collect();
    for expected in P2C_COMMANDS {
        assert!(
            names.contains(&expected),
            "missing /{expected} in {names:?}"
        );
    }
    assert_eq!(SLASH_COMMANDS.len(), 71, "catalog must hold 71 commands");
    assert_eq!(SLASH_COMMANDS[1].name, "plan", "/plan must stay at index 1");
}

#[test]
fn every_p2c_command_emits_a_slash_intent_with_args() {
    let mut a = app();
    for name in P2C_COMMANDS {
        let out = submit(&mut a, &format!("/{name}   some args  "));
        assert_eq!(
            out,
            vec![TuiIntent::Slash {
                name: name.to_string(),
                args: "some args".to_string(),
            }],
            "/{name} must emit a Slash intent with trimmed args"
        );
    }
}

#[test]
fn help_is_three_columns_capped_at_24_rows_and_88_columns() {
    let lines = help_lines();
    let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
    assert!(
        lines.len() <= HELP_MAX_ROWS,
        "help is {} rows; must stay at or under {HELP_MAX_ROWS}",
        lines.len()
    );
    assert_eq!(
        lines.len(),
        rows + 1,
        "ceil(60/3) command rows plus one legend row"
    );
    for line in &lines {
        let w: usize = unicode_width(line);
        assert!(
            w <= HELP_MAX_WIDTH,
            "help row is {w} cells (max {HELP_MAX_WIDTH}): {line}"
        );
    }
    // Every command row is a clean rectangle.
    for (i, line) in lines.iter().take(rows).enumerate() {
        assert_eq!(
            unicode_width(line),
            HELP_ROW_WIDTH,
            "row {i} is ragged: {line:?}"
        );
    }
    // All 60 command names appear.
    let joined = lines.join("\n");
    for cmd in SLASH_COMMANDS {
        assert!(
            joined.contains(&format!("/{}", cmd.name)),
            "missing /{} in /help",
            cmd.name
        );
    }
    // The key legend substrings still appear on the final row.
    let legend = lines.last().expect("legend");
    for needle in [
        "Ctrl+T thinking",
        "Ctrl+O tools",
        "Ctrl+K kill",
        "Ctrl+Y yank",
        "Ctrl+B cockpit",
        "Esc cancel",
    ] {
        assert!(legend.contains(needle), "missing {needle} in {legend:?}");
    }
}

#[test]
fn help_columns_start_at_exact_fixed_cells_on_every_row() {
    let lines = help_lines();
    let rows = SLASH_COMMANDS.len().div_ceil(HELP_COLUMNS);
    for (i, line) in lines.iter().take(rows).enumerate() {
        let chars: Vec<char> = line.chars().collect();
        for (col, stop) in [
            (0usize, HELP_GUTTER),
            (1, HELP_COLUMN_STOP),
            (2, HELP_COLUMN_STOP_2),
        ] {
            let Some(cmd) = SLASH_COMMANDS.get(i * HELP_COLUMNS + col) else {
                continue;
            };
            let cell: String = chars.iter().skip(stop).take(HELP_NAME_WIDTH).collect();
            assert!(
                cell.starts_with(&format!("/{}", cmd.name)),
                "row {i} col {col}: expected /{} at cell {stop}, got {cell:?} in {line:?}",
                cmd.name
            );
            // Description column starts right after the name field.
            assert_eq!(
                chars.get(stop + HELP_NAME_WIDTH),
                Some(&' '),
                "row {i} col {col}: description separator missing: {line:?}"
            );
        }
    }
}

#[test]
fn help_renders_three_columns_on_a_120x30_screen() {
    let mut a = app();
    let out = submit(&mut a, "/help");
    assert!(out.is_empty(), "/help is handled locally: {out:?}");
    let rows = render_rows(&a, 120, 32);
    let text = rows.join("\n");
    assert!(text.contains("commands:"), "{text}");
    assert!(text.contains("/hud"), "{text}");
    // The row carrying `/hud` also carries the second and third commands.
    let hud_row = rows
        .iter()
        .find(|r| r.contains("/hud"))
        .expect("row with /hud");
    assert!(hud_row.contains("/plan"), "{hud_row:?}");
    assert!(hud_row.contains("/model"), "{hud_row:?}");
}

#[test]
fn help_still_shows_commands_on_a_narrow_terminal() {
    let mut a = app();
    let _ = submit(&mut a, "/help");
    let text = render_rows(&a, 80, 32).join("\n");
    assert!(text.contains("commands:"), "{text}");
}

#[test]
fn no_emoji_in_the_p2c_surfaces() {
    let mut a = app();
    let _ = submit(&mut a, "/help");
    let text = render_rows(&a, 120, 30).join("\n");
    for ch in text.chars() {
        assert!(
            (ch as u32) < 0x2F00,
            "pictographic/emoji character U+{:04X} on the /help screen",
            ch as u32
        );
    }
}
