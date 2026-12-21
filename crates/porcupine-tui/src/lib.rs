//! `porcupine-tui`: the native Ember Neon Cockpit HUD.
//!
//! A ratatui 0.29 + crossterm 0.28 terminal UI: pinned top HUD rail, a
//! full-height right cockpit panel (PLAN + SUBAGENTS), a multi-line composer
//! with slash-command autocomplete and a single-line context-fuel footer.
//!
//! [`TuiApp`] is pure state + rendering (`render` into any [`ratatui::Frame`]);
//! [`TuiTerminal`] owns the real terminal guard.

pub mod app;
pub mod ask;
pub mod at_files;
pub mod commands;
pub mod diff;
pub mod draw;
pub mod fuzzy;
pub mod hyperlinks;
pub mod images;
pub mod keys;
pub mod markdown;
pub mod markdown_viewer;
pub mod math;
pub mod picker;
pub mod selection;
pub mod terminal;
pub mod textwrap;
pub mod theme;
pub mod virtualize;

pub use app::{
    AskModal, Block, BlockStyle, LoginMethod, ModelChoice, ProviderChoice, SessionChoice,
    SettingChange, SidebarTask, TreeChoice, TuiApp, TuiIntent, TuiOptions, COCKPIT_MIN_WIDTH,
    COCKPIT_WIDTH, MAX_BLOCKS, MAX_HISTORY, SUBAGENT_CAP, THINKING_LEVELS,
};
pub use commands::{SlashCommand, SLASH_COMMANDS};
pub use fuzzy::{fuzzy_filter, fuzzy_match, FuzzyMatch};
pub use keys::KeyAction;
pub use picker::{InputField, MultiSelect, PickOutcome, Picker, PickerItem, SecondStep};
pub use terminal::{spawn_input_reader, TuiTerminal};

use ratatui::Frame;

impl TuiApp {
    /// Render the whole cockpit into `frame`.
    pub fn render(&self, frame: &mut Frame<'_>) {
        draw::render(self, frame.buffer_mut());
    }
}
