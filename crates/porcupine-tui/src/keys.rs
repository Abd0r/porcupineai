//! Shared key vocabulary. `TuiApp::handle_key` performs the actual mutations;
//! this module gives tests and callers a readable classification of a key
//! event (e.g. asserting that Enter means "submit").

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// High-level meaning of a key press in the cockpit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyAction {
    /// Plain Enter: send the composer contents.
    Submit,
    /// Alt+Enter (or Shift+Enter): insert a newline.
    Newline,
    /// Tab: accept the highlighted autocomplete command.
    AcceptCompletion,
    /// Esc: close the popup or interrupt a running turn.
    Escape,
    /// Ctrl+C: interrupt while working, clear the composer otherwise.
    CtrlC,
    /// Ctrl+D: quit when the composer is empty.
    CtrlD,
    /// Ctrl+B: toggle the cockpit panel.
    ToggleHud,
    /// Up arrow.
    HistoryPrev,
    /// Down arrow.
    HistoryNext,
    /// PgUp.
    PageUp,
    /// PgDn.
    PageDown,
    /// Any other character insertion.
    Insert,
    /// Anything else.
    Other,
}

impl KeyAction {
    /// Classify a key event consistently with [`crate::TuiApp::handle_key`].
    pub fn from_key(key: KeyEvent) -> Self {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            KeyCode::Enter if alt || shift => KeyAction::Newline,
            KeyCode::Enter => KeyAction::Submit,
            KeyCode::Tab => KeyAction::AcceptCompletion,
            KeyCode::Esc => KeyAction::Escape,
            KeyCode::Char('c') if ctrl => KeyAction::CtrlC,
            KeyCode::Char('d') if ctrl => KeyAction::CtrlD,
            KeyCode::Char('b') if ctrl => KeyAction::ToggleHud,
            KeyCode::Up => KeyAction::HistoryPrev,
            KeyCode::Down => KeyAction::HistoryNext,
            KeyCode::PageUp => KeyAction::PageUp,
            KeyCode::PageDown => KeyAction::PageDown,
            KeyCode::Char(_) if !ctrl => KeyAction::Insert,
            _ => KeyAction::Other,
        }
    }
}
