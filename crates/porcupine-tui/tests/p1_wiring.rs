//! Sprint P1 lead wiring tests: Ctrl+T / Ctrl+O display flags, `@file`
//! completion popup, workspace file scanning and the `/settings` modal.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use porcupine_tui::{SettingChange, TuiApp, TuiIntent, TuiOptions};
use std::path::PathBuf;

fn options() -> TuiOptions {
    TuiOptions {
        cwd: PathBuf::from("."),
        git_branch: None,
        model_label: "test-model".into(),
        thinking_level: porcupine_core::ThinkingLevel::Medium,
        mode: porcupine_core::InteractionMode::Normal,
        hud_mode: porcupine_core::HudMode::Cockpit,
        version: "test".into(),
        startup_summary: "test".into(),
    }
}

fn app() -> TuiApp {
    TuiApp::new(options())
}

fn press(a: &mut TuiApp, code: KeyCode, mods: KeyModifiers) -> Vec<TuiIntent> {
    let key = KeyEvent {
        code,
        modifiers: mods,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    };
    a.handle_key(key)
}

fn type_text(a: &mut TuiApp, text: &str) -> Vec<TuiIntent> {
    let mut out = Vec::new();
    for ch in text.chars() {
        out.extend(press(a, KeyCode::Char(ch), KeyModifiers::NONE));
    }
    out
}

fn submit(a: &mut TuiApp, text: &str) -> Vec<TuiIntent> {
    let _ = type_text(a, text);
    press(a, KeyCode::Enter, KeyModifiers::NONE)
}

#[test]
fn ctrl_t_and_ctrl_o_toggle_display_flags() {
    let mut a = app();
    assert!(!a.thinking_expanded());
    assert!(!a.tools_expanded());

    let out = press(&mut a, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(out.is_empty());
    assert!(a.thinking_expanded());
    press(&mut a, KeyCode::Char('t'), KeyModifiers::CONTROL);
    assert!(!a.thinking_expanded());

    press(&mut a, KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(a.tools_expanded());
    press(&mut a, KeyCode::Char('o'), KeyModifiers::CONTROL);
    assert!(!a.tools_expanded());

    // Setters used by the `/settings` modal.
    a.set_thinking_expanded(true);
    assert!(a.thinking_expanded());
    a.set_tools_expanded(true);
    assert!(a.tools_expanded());
}

#[test]
fn at_file_popup_splices_the_selected_path() {
    let mut a = app();
    a.set_workspace_files(vec![
        "README.md".into(),
        "src/lib.rs".into(),
        "src/main.rs".into(),
    ]);
    type_text(&mut a, "check @src/ma");
    assert!(a.popup_open(), "typing an @token opens the file popup");
    assert_eq!(a.popup_len(), 1);

    // Tab accepts the highlighted candidate and appends a trailing space.
    let out = press(&mut a, KeyCode::Tab, KeyModifiers::NONE);
    assert!(out.is_empty());
    assert_eq!(a.input_text(), "check @src/main.rs ");
    assert!(!a.popup_open());

    // Submitting now sends the spliced text.
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(&out[..], [TuiIntent::Submit(text)] if text.trim_end() == "check @src/main.rs"),
        "expected Submit with the spliced path, got {out:?}"
    );
}

#[test]
fn at_file_popup_esc_closes_and_email_like_text_does_not_open() {
    let mut a = app();
    a.set_workspace_files(vec!["src/main.rs".into()]);
    type_text(&mut a, "mail a@example.com");
    assert!(!a.popup_open(), "an email-like @ is not a file mention");

    type_text(&mut a, " @src");
    assert!(a.popup_open());
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!a.popup_open());

    // Empty query after `@` lists files.
    type_text(&mut a, " @");
    assert!(a.popup_open());
    assert_eq!(a.popup_len(), 1);
}

#[test]
fn rescan_workspace_files_indexes_a_temp_dir() {
    let dir = std::env::temp_dir().join(format!(
        "porcupine-p1-at-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("README.md"), "# hi\n").unwrap();

    let mut a = app();
    let count = a.rescan_workspace_files(&dir);
    assert_eq!(count, 2);
    assert_eq!(a.workspace_file_count(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn settings_modal_cycles_theme_and_toggles_sandbox() {
    let mut a = app();
    a.set_sandbox_enabled(false);
    a.set_collapse_thinking(true);

    let out = submit(&mut a, "/settings");
    assert!(out.is_empty());
    assert!(a.modal_open());
    assert_eq!(a.modal_title(), Some("Settings"));

    // First row is Theme: Enter cycles to the next built-in theme and emits.
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        a.modal_open(),
        "the settings modal stays open after a change"
    );
    assert!(
        matches!(
            &out[..],
            [TuiIntent::SettingChanged(SettingChange::Theme(name))] if !name.is_empty()
        ),
        "expected SettingChanged::Theme, got {out:?}"
    );

    // Move down to the Sandbox row (theme, hud_mode, mode, thinking, sandbox).
    for _ in 0..4 {
        press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    }
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        &out[..],
        [TuiIntent::SettingChanged(SettingChange::Sandbox(true))]
    ));
    assert!(a.modal_open());

    // Esc closes without an intent.
    let out = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(out.is_empty());
    assert!(!a.modal_open());
}

#[test]
fn settings_modal_cycling_thinking_and_collapse_emits_changes() {
    let mut a = app();
    submit(&mut a, "/settings");
    // theme -> hud -> mode -> thinking
    for _ in 0..3 {
        press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    }
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(
            &out[..],
            [TuiIntent::SettingChanged(SettingChange::Thinking(level))] if level == "high"
        ),
        "expected thinking high, got {out:?}"
    );

    press(&mut a, KeyCode::Down, KeyModifiers::NONE); // sandbox
    press(&mut a, KeyCode::Down, KeyModifiers::NONE); // collapse thinking
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(matches!(
        &out[..],
        [TuiIntent::SettingChanged(SettingChange::CollapseThinking(
            false
        ))]
    ));
    // Toggling collapse-thinking expands thinking blocks right away.
    assert!(a.thinking_expanded());
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
}

#[test]
fn settings_modal_subagent_model_defaults_to_not_set_and_opens_picker() {
    let mut a = app();
    a.set_model_choices(vec![porcupine_tui::ModelChoice::new(
        "openai",
        "gpt-4o-mini",
    )]);
    submit(&mut a, "/settings");
    assert!(a.modal_open());

    // Move down to the Subagent model row (theme, hud_mode, mode, thinking, sandbox, collapse, subagent_model).
    for _ in 0..6 {
        press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    }
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(out.is_empty(), "opening subagent model picker emits no intent");
    assert!(a.modal_open());

    // First item is `not set (inherit active model)`; Down selects openai/gpt-4o-mini.
    press(&mut a, KeyCode::Down, KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(
            &out[..],
            [TuiIntent::SettingChanged(SettingChange::SubagentModel(Some(ref m)))]
                if m == "openai/gpt-4o-mini"
        ),
        "expected SubagentModel(Some), got {out:?}"
    );
    // Reopens /settings on the subagent_model row; Enter opens picker again.
    assert!(a.modal_open());
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(out.is_empty());

    // Clear back to None.
    // Because the previously-selected model is focused on open, Up moves back to `not set`.
    press(&mut a, KeyCode::Up, KeyModifiers::NONE);
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(
            &out[..],
            [TuiIntent::SettingChanged(SettingChange::SubagentModel(None))]
        ),
        "expected SubagentModel(None), got {out:?}"
    );
    press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
}

#[test]
fn working_turn_queues_follow_ups_on_enter_and_steers_on_tab_or_slash() {
    let mut a = app();
    a.handle_agent_event(porcupine_core::AgentEvent::TurnStarted {
        turn_id: "t1".into(),
        session_id: "s1".into(),
    });
    assert!(a.is_working());
    assert_eq!(a.queued_follow_ups(), 0);

    // Enter while working queues a follow-up prompt.
    let out = submit(&mut a, "then run the tests");
    assert_eq!(out, vec![TuiIntent::FollowUp("then run the tests".into())]);
    assert_eq!(a.queued_follow_ups(), 1);

    // Tab while working with typed text instantly steers the active turn.
    type_text(&mut a, "actually skip lint");
    let out = press(&mut a, KeyCode::Tab, KeyModifiers::NONE);
    assert_eq!(out, vec![TuiIntent::Steer("actually skip lint".into())]);
    assert_eq!(a.queued_follow_ups(), 1);

    // Explicit `/steer` also emits Steer.
    let out = submit(&mut a, "/steer focus on runtime.rs");
    assert_eq!(out, vec![TuiIntent::Steer("focus on runtime.rs".into())]);

    // Turn finish clears the queued counter.
    a.handle_agent_event(porcupine_core::AgentEvent::TurnFinished {
        turn_id: "t1".into(),
        session_id: "s1".into(),
        text: "done".into(),
        stop_reason: "stop".into(),
        usage: porcupine_core::Usage::default(),
        cost_usd: 0.0,
    });
    assert!(!a.is_working());
    assert_eq!(a.queued_follow_ups(), 0);
}

#[test]
fn up_arrow_edits_queued_follow_up_and_queue_clear_emits_intent() {
    let mut a = app();
    a.handle_agent_event(porcupine_core::AgentEvent::TurnStarted {
        turn_id: "t1".into(),
        session_id: "s1".into(),
    });
    let _ = submit(&mut a, "first follow-up");
    let _ = submit(&mut a, "second follow-up");
    assert_eq!(a.queued_follow_ups(), 2);

    // Up on empty composer pops the last queued prompt for editing.
    let out = press(&mut a, KeyCode::Up, KeyModifiers::NONE);
    assert_eq!(out, vec![TuiIntent::PopFollowUp]);
    assert_eq!(a.input_text(), "second follow-up");
    assert_eq!(a.queued_follow_ups(), 1);

    // `/queue clear` clears remaining queued prompts.
    a.set_input("");
    let out = submit(&mut a, "/queue clear");
    assert_eq!(out, vec![TuiIntent::ClearFollowUps]);
    assert_eq!(a.queued_follow_ups(), 0);
}

#[test]
fn ctrl_f_search_ctrl_k_palette_and_ctrl_y_copy_work_end_to_end() {
    let mut a = app();
    a.set_system_clipboard_enabled(false);
    a.handle_agent_event(porcupine_core::AgentEvent::Message {
        message: porcupine_core::Message::assistant(vec![porcupine_core::ContentBlock::text(
            "Found a needle in the haystack.\nSecond line here.",
        )]),
    });

    // Ctrl+Y copies latest assistant response when composer & kill ring are empty.
    let out = press(&mut a, KeyCode::Char('y'), KeyModifiers::CONTROL);
    assert!(out.is_empty());
    assert_eq!(
        a.clipboard_text(),
        Some("Found a needle in the haystack.\nSecond line here.")
    );

    // Ctrl+F opens transcript search, types query, Esc closes.
    let _ = press(&mut a, KeyCode::Char('f'), KeyModifiers::CONTROL);
    assert!(a.search_open());
    let _ = type_text(&mut a, "needle");
    let _ = press(&mut a, KeyCode::Esc, KeyModifiers::NONE);
    assert!(!a.search_open());

    // Ctrl+K opens unified command palette and runs a mode switch.
    let _ = press(&mut a, KeyCode::Char('k'), KeyModifiers::CONTROL);
    assert!(a.modal_open());
    let _ = type_text(&mut a, "Mode: auto");
    let out = press(&mut a, KeyCode::Enter, KeyModifiers::NONE);
    assert!(
        matches!(
            &out[..],
            [TuiIntent::Slash { ref name, ref args }] if name == "mode" && args == "auto"
        ),
        "expected Mode: auto slash intent, got {out:?}"
    );
    assert!(!a.modal_open());
}

#[test]
fn per_block_expand_and_scroll_pinning_behave_cleanly() {
    let mut a = app();
    for i in 0..30 {
        a.handle_agent_event(porcupine_core::AgentEvent::ToolFinished {
            call_id: format!("c{i}"),
            name: "bash".into(),
            is_error: false,
            output_preview: format!("line 1 of tool {i}\nline 2 of tool {i}\nline 3 of tool {i}"),
            duration_ms: 12,
        });
    }
    assert!(!a.is_block_expanded(2));
    assert!(a.toggle_block_expanded(2));
    assert!(a.is_block_expanded(2));
    assert!(!a.toggle_block_expanded(2));

    // Scroll pinning: scroll up so `!is_following()`, render, push new lines,
    // and verify the pinned scroll offset grows by the added line count.
    let mut vt = porcupine_tui::virtualize::VirtualTranscript::new();
    let s1 = vt.visible_slice_pinned(&a, 80, 10);
    a.commit_scroll_pin();
    a.scroll_up(5);
    assert!(!a.is_following());
    let _ = vt.visible_slice_pinned(&a, 80, 10);
    a.commit_scroll_pin();
    let before_scroll = a.scroll_offset();
    let before_total = s1.total_lines;

    a.handle_agent_event(porcupine_core::AgentEvent::Message {
        message: porcupine_core::Message::assistant(vec![porcupine_core::ContentBlock::text(
            "brand new streamed paragraph",
        )]),
    });
    let s2 = vt.visible_slice_pinned(&a, 80, 10);
    a.commit_scroll_pin();
    let added = s2.total_lines - before_total;
    assert!(added > 0);
    assert_eq!(a.scroll_offset(), before_scroll + added);
}
