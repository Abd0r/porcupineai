//! [`TuiApp`]: the pure, render-and-state half of the Porcupine cockpit.
//!
//! `TuiApp` owns no terminal. It is fed [`AgentEvent`]s, key presses and tick
//! updates, and it renders itself into any [`ratatui::Frame`]. Every widget in
//! the HUD is drawn by hand into the frame buffer using [`crate::draw`] so the
//! layout is fully deterministic and testable with `TestBackend`.

use crate::commands::{autocomplete_matches, help_lines, SlashCommand};
use crate::picker::{InputField, PickOutcome, Picker, PickerItem, SecondStep};
use crate::textwrap;
use porcupine_core::{
    AgentEvent, ContentBlock, HudMode, InteractionMode, Message, PlanRecord, PlanStep,
    PlanStepStatus, Role, StreamEvent, SubagentRunInfo, ThinkingLevel, Usage,
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use std::path::PathBuf;
use std::time::Instant;

/// Maximum number of transcript blocks kept in memory.
pub const MAX_BLOCKS: usize = 2000;
/// Maximum number of input history entries.
pub const MAX_HISTORY: usize = 200;
/// Maximum number of live blocks mutated by streaming deltas.
const MAX_STREAM_BYTES: usize = 96 * 1024;
/// Default subagent concurrency cap shown in the cockpit header.
pub const SUBAGENT_CAP: usize = 3;
/// Cockpit panel width, including its left border column.
pub const COCKPIT_WIDTH: u16 = 32;
/// Minimum terminal width for the cockpit panel.
pub const COCKPIT_MIN_WIDTH: u16 = 104;
/// Height of the chat composer at its smallest.
pub(crate) const EDITOR_MIN_HEIGHT: u16 = 3;
/// Maximum height of the chat composer.
pub(crate) const EDITOR_MAX_HEIGHT: u16 = 5;
/// Number of kills kept in the editor kill ring (`Ctrl+K` / `Ctrl+Y`).
pub(crate) const KILL_RING_CAP: usize = 32;

/// Construction options for [`TuiApp`].
#[derive(Clone)]
pub struct TuiOptions {
    pub cwd: PathBuf,
    pub git_branch: Option<String>,
    pub model_label: String,
    pub thinking_level: ThinkingLevel,
    pub mode: InteractionMode,
    pub hud_mode: HudMode,
    pub version: String,
    /// Short one-line summary for the startup screen (already compact).
    pub startup_summary: String,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            cwd: PathBuf::from("."),
            git_branch: None,
            model_label: "unknown".to_string(),
            thinking_level: ThinkingLevel::Medium,
            mode: InteractionMode::Normal,
            hud_mode: HudMode::Cockpit,
            version: "0.1.0".to_string(),
            startup_summary: "type a prompt to begin".to_string(),
        }
    }
}

/// Side effects the event loop must perform in response to a key press.
#[derive(Debug, Clone, PartialEq)]
pub enum TuiIntent {
    Submit(String),
    /// Queue a follow-up prompt to run turn-based after the current turn ends.
    FollowUp(String),
    /// Pop the most recently queued follow-up prompt (user pressed Up to edit it).
    PopFollowUp,
    /// Clear all queued follow-up prompts.
    ClearFollowUps,
    /// Instantly inject a steering prompt into the active turn before the next step.
    Steer(String),
    Slash {
        name: String,
        args: String,
    },
    Clear,
    Interrupt,
    Quit,
    /// `/theme` picker (or `/theme <name>`) confirmed a theme. The host
    /// persists it; the TUI has already applied it live.
    SetTheme(String),
    /// `/model` picker confirmed a model.
    SetModel {
        provider: String,
        model: String,
    },
    /// `/thinking` picker confirmed a thinking level (`off`..`max`).
    SetThinking(String),
    /// `/resume` picker confirmed a session id.
    ResumeSession {
        id: String,
    },
    /// `/login` picker finished: either the OAuth flow or a pasted API key.
    Login {
        provider: String,
        method: LoginMethod,
    },
    /// `/settings` modal changed one persisted setting. The host applies and
    /// saves it (`settings.json`).
    SettingChanged(SettingChange),
    /// `/scoped-models` multi-select confirmed: `"provider/model"` refs of every
    /// checked row, in list order. An empty vec means "all models allowed".
    SetScopedModels(Vec<String>),
    /// The `ask_question` modal answered. `answer` is the chosen option text or
    /// the typed free text; `""` means the user cancelled (Esc).
    AskQuestionAnswer {
        id: String,
        answer: String,
    },
    /// The `/tree` modal asked to fork a session at an entry (`f` key).
    ForkSession {
        id: String,
        at_entry_id: Option<String>,
    },
    /// The interactive `/plan` editor replaced or cleared the active plan.
    UpdatePlan(Option<PlanRecord>),
    /// `Ctrl+G`: open the current composer buffer in `$VISUAL` / `$EDITOR`.
    OpenExternalEditor,
}

/// A single persisted setting toggled from the `/settings` modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SettingChange {
    /// Theme name (from `theme_names()`).
    Theme(String),
    /// HUD layout label (`cockpit` / `compact` / `minimal`).
    HudMode(String),
    /// Interaction mode label (`ASK` / `NORMAL` / `AUTO`).
    Mode(String),
    /// Thinking level (`off`..`max`).
    Thinking(String),
    /// Sandbox flag.
    Sandbox(bool),
    /// Whether finalized thinking blocks start collapsed.
    CollapseThinking(bool),
    /// Optional subagent model override (`Some("provider/model")` or `None` = not set).
    SubagentModel(Option<String>),
    /// Maximum number of concurrent subagents (`1..=12`).
    SubagentLimit(usize),
    /// Optional default subagent reasoning level (`None` = inherit Main Agent).
    SubagentThinking(Option<String>),
}

/// How the user chose to authenticate a provider in the `/login` picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoginMethod {
    /// Run the provider's OAuth flow.
    OAuth,
    /// The user pasted an API key into the masked input.
    ApiKey { key: String },
}

/// One selectable model in the `/model` picker (injected by the host CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    /// Provider id, e.g. `anthropic`.
    pub provider: String,
    /// Model id, e.g. `claude-sonnet-4-20250514`.
    pub model: String,
    /// Display label shown in the list (defaults to the model id).
    pub label: String,
    /// Context window in tokens, right-aligned in the row.
    pub context_window: Option<u32>,
    /// Extra tag shown next to the label (e.g. `[fast]`).
    pub badge: Option<String>,
    /// `true` for the currently active model (drawn with `●`).
    pub active: bool,
}

impl ModelChoice {
    /// Convenience constructor: label defaults to `model`.
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        let model = model.into();
        Self {
            provider: provider.into(),
            label: model.clone(),
            model,
            context_window: None,
            badge: None,
            active: false,
        }
    }
}

/// One selectable session in the `/resume` picker (injected by the host CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionChoice {
    /// Session id.
    pub id: String,
    /// Human timestamp of the last activity (pre-formatted).
    pub timestamp: String,
    /// Number of messages in the session.
    pub message_count: usize,
    /// First-prompt preview (single line).
    pub preview: String,
}

/// One selectable provider in the `/login` picker (injected by the host CLI).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderChoice {
    /// Provider id, e.g. `openai`.
    pub provider: String,
    /// `true` when credentials already exist (`✓` marker + `[configured]`).
    pub configured: bool,
    /// Where the credentials came from, e.g. `env: OPENAI_API_KEY`.
    pub source: String,
    /// `true` when the provider supports an OAuth login flow.
    pub supports_oauth: bool,
}

/// One node of the session tree shown by the `/tree` modal (injected by the
/// host CLI, already in display order: depth-first, roots first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeChoice {
    /// Session id.
    pub id: String,
    /// Parent session id (`None` for a root).
    pub parent_id: Option<String>,
    /// Nesting depth, `0` for a root.
    pub depth: usize,
    /// Human timestamp of the session's last activity (pre-formatted).
    pub timestamp: String,
    /// First-prompt preview (single line).
    pub preview: String,
    /// `true` for the currently active session (`●` marker).
    pub active: bool,
}

/// Visual style of a transcript block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlockStyle {
    User,
    Assistant,
    Thinking,
    Tool,
    ToolError,
    Notice,
    Error,
    Info,
    /// Inline terminal image: the block text is either a Kitty/iTerm2 escape
    /// sequence ([`crate::images`]) or the escape-free placeholder line.
    Image,
}

/// One logical block in the transcript.
#[derive(Debug, Clone)]
pub struct Block {
    pub style: BlockStyle,
    pub text: String,
    pub title: Option<String>,
    /// Optional tool `call_id` so parallel tool calls update their exact card
    /// in-place (`ToolCallStart` -> `ToolStarted` -> `ToolFinished`).
    pub call_id: Option<String>,
    /// Live block: future deltas append here (streaming assistant text).
    pub live: bool,
}

/// A tool invocation currently waiting for its result.
struct PendingTool {
    call_id: String,
}

thread_local! {
    static VIEWER_METRICS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

/// What kind of candidates the composer popup is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PopupKind {
    /// Slash commands at the start of the composer (`/...`).
    Slash,
    /// Workspace files referenced by an active `@token`.
    File,
}

/// State of the composer autocomplete popup (slash commands or `@file`s).
#[derive(Debug, Clone)]
pub(crate) struct Popup {
    /// Slash-command or `@file` popup.
    pub kind: PopupKind,
    /// Full command names matching the current input prefix (`Slash` only).
    pub candidates: Vec<&'static SlashCommand>,
    /// Workspace file paths matching the active `@token` (`File` only).
    pub files: Vec<String>,
    /// Byte range `(start, end)` of the `@token` being completed (`File` only).
    pub span: Option<(usize, usize)>,
    /// Highlighted candidate (never rendered twice).
    pub selected: usize,
}

impl Popup {
    /// Number of candidates in this popup.
    pub(crate) fn len(&self) -> usize {
        match self.kind {
            PopupKind::Slash => self.candidates.len(),
            PopupKind::File => self.files.len(),
        }
    }
}

/// Which interactive flow an open [`Modal`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ModalKind {
    Theme,
    Model,
    Thinking,
    Resume,
    Login,
    Settings,
    /// `/tree` session branch browser.
    Tree,
    /// `/scoped-models` multi-select checklist.
    ScopedModels,
    /// `ask_question` tool prompt (rendered by [`crate::ask`]).
    Ask,
    /// Full-screen scrollable markdown viewer (`show_markdown` / `/view <file>`).
    MarkdownViewer,
    /// Interactive `/plan` editor (add/delete steps, cycle status, set goal, clear).
    Plan,
    /// Subagent model picker opened from `/settings`.
    SubagentModel,
    /// Unified `Ctrl+K` command palette (commands, pickers, models, sessions).
    Palette,
}

/// Active `Ctrl+F` in-transcript incremental search state.
#[derive(Debug, Clone, Default)]
pub(crate) struct TranscriptSearch {
    pub query: String,
    pub matches: Vec<usize>,
    pub current: usize,
}

/// An open modal picker plus what `/theme` needs to revert a live preview.
#[derive(Debug, Clone)]
pub(crate) struct Modal {
    pub kind: ModalKind,
    pub picker: Picker,
    /// Theme that was active before the `/theme` modal opened (reverted on Esc).
    pub previous_theme: Option<String>,
    /// Provider id picked in `/login` step 1.
    pub login_provider: Option<String>,
    /// `true` while `/login` is showing the masked API-key field.
    pub login_api_key: bool,
    /// `ask_question` prompt state when `kind == ModalKind::Ask`.
    pub ask: Option<AskModal>,
    /// Markdown viewer state when `kind == ModalKind::MarkdownViewer`.
    pub viewer: Option<crate::markdown_viewer::MarkdownViewerModal>,
}

/// State of the interactive `ask_question` prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskModal {
    /// Tool-call id echoed back in [`TuiIntent::AskQuestionAnswer`].
    pub id: String,
    /// The question text (already sanitized to single lines).
    pub question: String,
    /// Numbered options (may be empty for a pure free-text question).
    pub options: Vec<String>,
    /// `true` when the user may type a custom answer next to the options.
    pub allow_free_text: bool,
    /// Highlighted option (index into `options`).
    pub selected: usize,
    /// Free-text input buffer.
    pub input: InputField,
    /// `true` while the user is typing into the free-text line.
    pub typing: bool,
}

/// One row displayed in the right-hand `◈ TASKS` cockpit section (background
/// commands and scheduled tasks).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SidebarTask {
    pub glyph: &'static str,
    pub active: bool,
    pub is_error: bool,
    pub label: String,
    pub detail: String,
}

/// The whole TUI state.
pub struct TuiApp {
    pub(crate) options: TuiOptions,
    // ---- transcript ----
    pub(crate) blocks: Vec<Block>,
    pub(crate) scroll: usize,
    pub(crate) follow: bool,
    // ---- input ----
    pub(crate) input: String,
    pub(crate) cursor: usize,
    pub(crate) selection_anchor: Option<usize>,
    undo_stack: Vec<(String, usize)>,
    redo_stack: Vec<(String, usize)>,
    /// Emacs-style kill ring: most recent kill last.
    pub(crate) kill_ring: Vec<String>,
    pub(crate) history: Vec<String>,
    pub(crate) history_nav: Option<usize>,
    history_stash: String,
    pub(crate) popup: Option<Popup>,
    /// Workspace files for `@file` completion (host-fed).
    pub(crate) workspace_files: Vec<String>,
    // ---- turn state ----
    working: bool,
    turn_started: Option<Instant>,
    elapsed_secs: u64,
    anim_tick: u64,
    active_tool: Option<String>,
    stream_active: bool,
    pending_tools: Vec<PendingTool>,
    last_stop_reason: Option<String>,
    // ---- hud state ----
    pub(crate) plan: Option<PlanRecord>,
    pub(crate) subagents: Vec<SubagentRunInfo>,
    pub(crate) sidebar_tasks: Vec<SidebarTask>,
    hud_mode: HudMode,
    hud_toggled: bool,
    usage: Usage,
    context_tokens: u64,
    context_window: u64,
    cost_usd: f64,
    subagent_cap: usize,
    cursor_pos: std::cell::Cell<Option<(u16, u16)>>,
    editor_inner_rect: std::cell::Cell<Option<(u16, u16, u16, u16)>>,
    // ---- modal picker ----
    pub(crate) modal: Option<Modal>,
    /// Host-injected model list for `/model`.
    pub(crate) model_choices: Vec<ModelChoice>,
    /// Host-injected session list for `/resume`.
    pub(crate) session_choices: Vec<SessionChoice>,
    /// Host-injected provider list for `/login`.
    pub(crate) login_choices: Vec<ProviderChoice>,
    /// Host-injected session tree for `/tree`.
    pub(crate) tree_choices: Vec<TreeChoice>,
    /// `"provider/model"` refs pre-checked in the `/scoped-models` modal.
    pub(crate) scoped_models: Vec<String>,
    /// Active thinking level name (`off`..`max`), for the `/thinking` marker.
    pub(crate) thinking_level: String,
    /// Supported thinking levels for the active model (in display order).
    thinking_levels: Vec<String>,
    /// Whether finalized thinking blocks render expanded (Ctrl+T toggles).
    pub(crate) thinking_expanded: bool,
    /// Whether tool blocks render their full output (Ctrl+O toggles).
    pub(crate) tools_expanded: bool,
    /// Whether `/trace` is on: every agent event also appends a compact
    /// `[trace] ...` notice row to the transcript.
    pub(crate) trace_enabled: bool,
    /// Sandbox flag displayed by the `/settings` modal (host-fed).
    pub(crate) setting_sandbox: bool,
    /// Collapse-thinking flag displayed by the `/settings` modal (host-fed).
    pub(crate) setting_collapse_thinking: bool,
    /// Optional subagent model override displayed by `/settings` (`None` = not set).
    pub(crate) setting_subagent_model: Option<String>,
    pub(crate) setting_subagent_limit: usize,
    pub(crate) setting_subagent_thinking: Option<String>,
    /// Internal clipboard buffer: the last selection copied with Cmd+C /
    /// Ctrl+Shift+C. Survives even when no system clipboard tool is available.
    pub(crate) clipboard: Option<String>,
    /// `true` (default) when copying also pushes the text to the system
    /// clipboard (`pbcopy` / `wl-copy` / `xclip`). Tests turn this off so they
    /// never touch the developer's clipboard.
    pub(crate) system_clipboard_enabled: bool,
    /// Drag text selection over the visible transcript (absolute screen cells).
    pub(crate) transcript_selection: crate::selection::TranscriptSelection,
    /// True while the gutter scrollbar is being dragged.
    pub(crate) scrollbar_dragging: bool,
    /// Last mouse click for multi-click (double = word, triple = line) detection.
    pub(crate) last_click: Option<(std::time::Instant, u16, u16, u8)>,
    /// Transient footer toast (auto-expires; briefly wakes the animation tick).
    pub(crate) toast: Option<crate::hyperlinks::Toast>,
    /// Transcript updates that arrived while scrolled up.
    pub(crate) unread_lines: usize,
    /// Current interpolated scroll position (0.0 = tail) for silky smooth glide.
    scroll_pos: f64,
    /// Target scroll position clamped to `[0, max_scroll]`.
    scroll_target: f64,
    /// Timestamp of the previous mouse-wheel tick for velocity-aware trackpad impulse.
    last_wheel_at: Option<std::time::Instant>,
    /// Prompt tokens from the most recent single API request (true context-window
    /// occupancy, as opposed to `self.usage` which holds cumulative session totals).
    last_request_prompt_tokens: Option<u64>,
    /// Follow-up prompts currently queued behind the live turn.
    queued_prompts: std::collections::VecDeque<String>,
    /// Last rendered total transcript lines (for zero-jump viewport pinning when scrolled up).
    prev_total_lines: std::cell::Cell<usize>,
    /// Uncommitted scroll-pin delta recorded during `draw_transcript`.
    pending_scroll_pin: std::cell::Cell<usize>,
    /// Individual tool/thinking block indices expanded by clicking that card.
    expanded_blocks: std::collections::HashSet<usize>,
    /// Active `Ctrl+F` in-transcript search bar.
    transcript_search: Option<TranscriptSearch>,
}

impl TuiApp {
    /// Build a fresh cockpit with the startup screen visible.
    pub fn new(options: TuiOptions) -> Self {
        let hud_mode = options.hud_mode;
        let options_thinking = options.thinking_level.as_str();
        Self {
            options,
            blocks: Vec::new(),
            scroll: 0,
            follow: true,
            input: String::new(),
            cursor: 0,
            selection_anchor: None,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
            kill_ring: Vec::new(),
            history: Vec::new(),
            history_nav: None,
            history_stash: String::new(),
            popup: None,
            workspace_files: Vec::new(),
            working: false,
            turn_started: None,
            elapsed_secs: 0,
            anim_tick: 0,
            active_tool: None,
            stream_active: false,
            pending_tools: Vec::new(),
            last_stop_reason: None,
            plan: None,
            subagents: Vec::new(),
            sidebar_tasks: Vec::new(),
            hud_mode,
            hud_toggled: false,
            usage: Usage::default(),
            context_tokens: 0,
            context_window: 0,
            cost_usd: 0.0,
            subagent_cap: SUBAGENT_CAP,
            modal: None,
            model_choices: Vec::new(),
            session_choices: Vec::new(),
            login_choices: Vec::new(),
            tree_choices: Vec::new(),
            scoped_models: Vec::new(),
            thinking_level: options_thinking.to_string(),
            thinking_levels: THINKING_LEVELS.iter().map(|s| (*s).to_string()).collect(),
            thinking_expanded: false,
            tools_expanded: false,
            trace_enabled: false,
            setting_sandbox: false,
            setting_collapse_thinking: true,
            setting_subagent_model: None,
            setting_subagent_limit: SUBAGENT_CAP,
            setting_subagent_thinking: None,
            clipboard: None,
            system_clipboard_enabled: true,
            transcript_selection: crate::selection::TranscriptSelection::default(),
            scrollbar_dragging: false,
            last_click: None,
            toast: None,
            unread_lines: 0,
            scroll_pos: 0.0,
            scroll_target: 0.0,
            last_wheel_at: None,
            last_request_prompt_tokens: None,
            queued_prompts: std::collections::VecDeque::new(),
            prev_total_lines: std::cell::Cell::new(0),
            pending_scroll_pin: std::cell::Cell::new(0),
            expanded_blocks: std::collections::HashSet::new(),
            transcript_search: None,
            cursor_pos: std::cell::Cell::new(None),
            editor_inner_rect: std::cell::Cell::new(None),
        }
    }

    pub fn options(&self) -> &TuiOptions {
        &self.options
    }

    /// `true` when finalized thinking blocks render expanded (Ctrl+T).
    pub fn thinking_expanded(&self) -> bool {
        self.thinking_expanded
    }

    /// `true` when tool blocks render their full output (Ctrl+O).
    pub fn tools_expanded(&self) -> bool {
        self.tools_expanded
    }

    /// `true` when `/trace` is on and every agent event also appends a compact
    /// `[trace] ...` notice row to the transcript.
    pub fn trace_enabled(&self) -> bool {
        self.trace_enabled
    }

    /// Toggle the raw event/tool trace; returns the new state.
    pub fn toggle_trace_enabled(&mut self) -> bool {
        self.trace_enabled = !self.trace_enabled;
        self.trace_enabled
    }

    /// `/view`: flip both `thinking_expanded` and `tools_expanded` together.
    ///
    /// When both surfaces are already expanded they both collapse; otherwise
    /// both expand. Returns the new expanded state.
    pub fn toggle_view_expanded(&mut self) -> bool {
        let expand = !(self.thinking_expanded && self.tools_expanded);
        self.thinking_expanded = expand;
        self.tools_expanded = expand;
        expand
    }

    /// Toggle finalized thinking block expansion; returns the new state.
    pub fn toggle_thinking_expanded(&mut self) -> bool {
        self.thinking_expanded = !self.thinking_expanded;
        self.thinking_expanded
    }

    /// Toggle tool block expansion; returns the new state.
    pub fn toggle_tools_expanded(&mut self) -> bool {
        self.tools_expanded = !self.tools_expanded;
        self.tools_expanded
    }

    /// Set whether finalized thinking blocks render expanded.
    pub fn set_thinking_expanded(&mut self, expanded: bool) {
        self.thinking_expanded = expanded;
    }

    /// Set whether tool blocks render their full output.
    pub fn set_tools_expanded(&mut self, expanded: bool) {
        self.tools_expanded = expanded;
    }

    /// Feed the sandbox flag displayed by the `/settings` modal.
    pub fn set_sandbox_enabled(&mut self, enabled: bool) {
        self.setting_sandbox = enabled;
    }

    /// Feed the collapse-thinking flag displayed by the `/settings` modal.
    pub fn set_collapse_thinking(&mut self, collapse: bool) {
        self.setting_collapse_thinking = collapse;
    }

    /// Feed the optional subagent model override displayed by `/settings`.
    pub fn set_subagent_model(&mut self, model: Option<String>) {
        self.setting_subagent_model = model.filter(|s| !s.trim().is_empty());
    }

    pub fn set_subagent_limit(&mut self, limit: usize) {
        let clamped = limit.clamp(1, 32);
        self.setting_subagent_limit = clamped;
        self.subagent_cap = clamped;
    }

    pub fn set_subagent_thinking(&mut self, level: Option<String>) {
        self.setting_subagent_thinking = level.filter(|s| !s.trim().is_empty());
    }

    // ------------------------------------------------------------------
    // Transcript
    // ------------------------------------------------------------------

    /// Number of transcript blocks (excludes the startup screen).
    pub fn transcript_len(&self) -> usize {
        self.blocks.len()
    }

    /// Mark all live thinking blocks as finalized so they immediately collapse
    /// into `▸ thinking · N lines · Ctrl+T` when the model moves on to text or
    /// tool calls.
    fn finalize_live_thinking(&mut self) {
        for b in self.blocks.iter_mut().rev() {
            if b.style == BlockStyle::Thinking && b.live {
                b.live = false;
            }
        }
    }

    /// Locate a live tool card by exact `call_id` first (so parallel tool calls
    /// never collide or leave orphan `running…` cards), falling back to an
    /// untagged live card with the same tool name.
    fn find_tool_block(&self, call_id: &str, name: &str) -> Option<usize> {
        if !call_id.is_empty() {
            if let Some(pos) = self.blocks.iter().rposition(|b| {
                b.style == BlockStyle::Tool && b.call_id.as_deref() == Some(call_id)
            }) {
                return Some(pos);
            }
        }
        self.blocks.iter().rposition(|b| {
            b.style == BlockStyle::Tool
                && b.live
                && b.call_id.is_none()
                && b.title.as_deref() == Some(name)
        })
    }

    /// Push a block, trimming the oldest entries when over the cap.
    fn push_block(
        &mut self,
        style: BlockStyle,
        text: impl Into<String>,
        title: Option<String>,
        live: bool,
    ) -> usize {
        let text = sanitize(&text.into());
        self.blocks.push(Block {
            style,
            text,
            title,
            call_id: None,
            live,
        });
        if self.blocks.len() > MAX_BLOCKS {
            let overflow = self.blocks.len() - MAX_BLOCKS;
            self.blocks.drain(0..overflow);
            self.scroll = self.scroll.saturating_sub(overflow);
        }
        if self.scroll > 0 {
            self.unread_lines = self.unread_lines.saturating_add(1);
        }
        self.blocks.len() - 1
    }

    /// Append text to the most recent live assistant block, creating one when
    /// the last block is not a live assistant block.
    fn append_stream(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let delta = sanitize(delta);
        if let Some(last) = self.blocks.last_mut() {
            if last.live {
                if last.text.len() + delta.len() > MAX_STREAM_BYTES {
                    let mut cut = last.text.len().saturating_sub(MAX_STREAM_BYTES / 2);
                    while cut < last.text.len() && !last.text.is_char_boundary(cut) {
                        cut += 1;
                    }
                    let tail = last.text.split_off(cut);
                    last.text = format!("…{tail}");
                }
                last.text.push_str(&delta);
                if self.scroll > 0 {
                    self.unread_lines = self.unread_lines.saturating_add(1);
                }
                return;
            }
        }
        self.push_block(BlockStyle::Assistant, delta, None, true);
    }

    /// Push a block verbatim: no [`sanitize`] pass, so inline-image escape
    /// sequences keep their `\x1b` control characters (stripping them would
    /// turn the graphic into garbled text). Used only for
    /// [`BlockStyle::Image`] rows built by [`crate::images`].
    fn push_raw_block(&mut self, style: BlockStyle, text: impl Into<String>) -> usize {
        self.blocks.push(Block {
            style,
            text: text.into(),
            title: None,
            call_id: None,
            live: false,
        });
        if self.blocks.len() > MAX_BLOCKS {
            let overflow = self.blocks.len() - MAX_BLOCKS;
            self.blocks.drain(0..overflow);
            self.scroll = self.scroll.saturating_sub(overflow);
        }
        self.blocks.len() - 1
    }

    /// Push a visible notice line (muted system block). Multi-line text is
    /// split into one block per line.
    pub fn push_notice(&mut self, text: &str) {
        let clean = sanitize(text);
        let mut pushed = false;
        for line in clean.split('\n') {
            self.push_block(BlockStyle::Notice, line.to_string(), None, false);
            pushed = true;
        }
        if !pushed {
            self.push_block(BlockStyle::Notice, String::new(), None, false);
        }
        self.follow = true;
    }

    /// Push an inline image block: `data` is base64 image bytes, `mime` the
    /// media type. The protocol is detected once ([`crate::images::detect_protocol`],
    /// honouring the test override). Terminals advertising neither Kitty nor
    /// iTerm2 get the escape-free placeholder `[image: mime · WxH · N bytes]`.
    ///
    /// The image is pushed as its own [`BlockStyle::Image`] block so the
    /// transcript renderer can emit it verbatim (no wrapping, no truncation).
    pub fn push_image(&mut self, mime: &str, data: &str) {
        let protocol = crate::images::detect_protocol();
        // Unknown pixel size: the block keeps the payload and the placeholder
        // reports `?x?`. A caller with real dimensions passes them via
        // `push_image_sized`.
        let lines = crate::images::render_image(protocol, mime, data, 0, 0, 0, 0);
        for line in lines {
            self.push_raw_block(BlockStyle::Image, line);
        }
        self.follow = true;
    }

    /// Push an inline image with known pixel and cell-box dimensions.
    pub fn push_image_sized(
        &mut self,
        mime: &str,
        data: &str,
        width: u32,
        height: u32,
        cols: u16,
        rows: u16,
    ) {
        let protocol = crate::images::detect_protocol();
        for line in crate::images::render_image(protocol, mime, data, width, height, cols, rows) {
            self.push_raw_block(BlockStyle::Image, line);
        }
        self.follow = true;
    }

    /// Convenience for image blocks arriving on an `AgentEvent` (or a
    /// `ContentBlock::Image`): no pixel dimensions, so a terminal without a
    /// protocol prints the `?x?` placeholder.
    fn push_image_block(&mut self, mime: &str, data: &str) {
        self.push_image(mime, data);
    }

    /// Clear the transcript and reset scroll/streaming state. Keeps options,
    /// HUD mode, composer contents and the input history.
    pub fn clear_transcript(&mut self) {
        self.blocks.clear();
        self.scroll = 0;
        self.scroll_pos = 0.0;
        self.scroll_target = 0.0;
        self.prev_total_lines.set(0);
        self.pending_scroll_pin.set(0);
        self.expanded_blocks.clear();
        self.last_request_prompt_tokens = None;
        self.follow = true;
        self.stream_active = false;
        self.pending_tools.clear();
        self.turn_started = None;
        self.elapsed_secs = 0;
        self.working = false;
    }

    /// Replace the transcript with persisted messages (used by `/resume`).
    /// Clears the transcript first, then renders every message block:
    /// user text, assistant text/thinking/tool-call, tool results, notices.
    pub fn load_history(&mut self, messages: &[Message]) {
        self.clear_transcript();
        for message in messages {
            self.push_message(message.clone());
        }
        self.scroll = 0;
        self.follow = true;
    }

    /// True while a turn is in flight.
    pub fn is_working(&self) -> bool {
        self.working
    }

    pub fn queued_follow_ups(&self) -> usize {
        self.queued_prompts.len()
    }

    pub fn queued_prompts(&self) -> &std::collections::VecDeque<String> {
        &self.queued_prompts
    }

    pub(crate) fn transcript_search(&self) -> Option<&TranscriptSearch> {
        self.transcript_search.as_ref()
    }

    pub fn search_open(&self) -> bool {
        self.transcript_search.is_some()
    }

    pub fn is_following(&self) -> bool {
        self.follow
    }

    pub fn scroll_offset(&self) -> usize {
        self.scroll
    }

    /// True if individual transcript block `idx` has been clicked open.
    pub fn is_block_expanded(&self, idx: usize) -> bool {
        self.expanded_blocks.contains(&idx)
    }

    /// Toggle individual expansion for a tool or thinking block.
    pub fn toggle_block_expanded(&mut self, idx: usize) -> bool {
        if self.expanded_blocks.remove(&idx) {
            false
        } else {
            self.expanded_blocks.insert(idx);
            true
        }
    }

    /// Copy the latest assistant response to clipboard with a toast.
    pub fn copy_last_assistant_response(&mut self) -> bool {
        let Some(text) = self
            .blocks
            .iter()
            .rev()
            .find(|b| b.style == BlockStyle::Assistant && !b.text.trim().is_empty())
            .map(|b| b.text.clone())
        else {
            self.set_toast("no assistant response to copy");
            return false;
        };
        let lines = text.lines().count().max(1);
        self.copy_text_to_clipboard(&text);
        self.set_toast(format!("copied response ({lines} lines)"));
        true
    }

    /// Open the unified `Ctrl+K` Command Palette (commands, pickers, modes, models, sessions).
    pub fn open_command_palette(&mut self) {
        let mut items: Vec<PickerItem> = vec![
            PickerItem::new("open:model", "Switch model").with_badge("picker"),
            PickerItem::new("open:theme", "Switch theme").with_badge("picker"),
            PickerItem::new("open:settings", "Open settings").with_badge("picker"),
            PickerItem::new("open:thinking", "Set thinking level").with_badge("picker"),
            PickerItem::new("open:plan", "Edit active plan").with_badge("picker"),
            PickerItem::new("open:resume", "Resume saved session").with_badge("picker"),
            PickerItem::new("action:search", "Search transcript (Ctrl+F)").with_badge("action"),
            PickerItem::new("action:copy", "Copy last response (Ctrl+Y)").with_badge("action"),
        ];
        for mode in ["auto", "normal", "ask"] {
            items.push(
                PickerItem::new(format!("mode:{mode}"), format!("Mode: {mode}"))
                    .with_badge("mode"),
            );
        }
        for cmd in crate::commands::SLASH_COMMANDS {
            items.push(
                PickerItem::new(format!("cmd:{}", cmd.name), format!("/{}", cmd.name))
                    .with_detail(cmd.description)
                    .with_badge("cmd"),
            );
        }
        for m in &self.model_choices {
            items.push(
                PickerItem::new(
                    format!("model:{}::{}", m.provider, m.model),
                    format!("{}/{}", m.provider, m.model),
                )
                .with_badge("model"),
            );
        }
        for s in self.session_choices.iter().take(12) {
            items.push(
                PickerItem::new(format!("session:{}", s.id), s.preview.clone())
                    .with_detail(s.timestamp.clone())
                    .with_badge("session"),
            );
        }
        let mut picker = Picker::new("Command palette", items);
        picker.hint = "type to filter · ↑/↓ move · Enter run · Esc close".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::Palette,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn apply_palette_pick(&mut self, id: &str, out: &mut Vec<TuiIntent>) {
        self.modal = None;
        if let Some(target) = id.strip_prefix("open:") {
            match target {
                "model" => self.open_model_picker(),
                "theme" => self.open_theme_picker(),
                "settings" => self.open_settings_picker(),
                "thinking" => self.open_thinking_picker(),
                "plan" => self.open_plan_editor(),
                "resume" => self.open_resume_picker(),
                _ => {}
            }
        } else if let Some(action) = id.strip_prefix("action:") {
            match action {
                "search" => self.open_transcript_search(),
                "copy" => {
                    self.copy_last_assistant_response();
                }
                _ => {}
            }
        } else if let Some(mode) = id.strip_prefix("mode:") {
            out.push(TuiIntent::Slash {
                name: "mode".to_string(),
                args: mode.to_string(),
            });
        } else if let Some(cmd) = id.strip_prefix("cmd:") {
            self.set_input(&format!("/{cmd}"));
            let emitted = self.submit(out);
            out.extend(emitted);
        } else if let Some(rest) = id.strip_prefix("model:") {
            if let Some((provider, model)) = rest.split_once("::") {
                out.push(TuiIntent::SetModel {
                    provider: provider.to_string(),
                    model: model.to_string(),
                });
            }
        } else if let Some(sid) = id.strip_prefix("session:") {
            out.push(TuiIntent::ResumeSession {
                id: sid.to_string(),
            });
        }
    }

    /// Open the `Ctrl+F` in-transcript search bar.
    pub fn open_transcript_search(&mut self) {
        self.transcript_search = Some(TranscriptSearch::default());
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> Vec<TuiIntent> {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => {
                self.transcript_search = None;
            }
            KeyCode::Char('f') if ctrl => {
                self.transcript_search = None;
            }
            KeyCode::Enter if shift => {
                self.step_search_match(-1);
            }
            KeyCode::Enter | KeyCode::Down => {
                self.step_search_match(1);
            }
            KeyCode::Up => {
                self.step_search_match(-1);
            }
            KeyCode::Backspace => {
                if let Some(s) = self.transcript_search.as_mut() {
                    s.query.pop();
                }
                self.refresh_search_matches();
            }
            KeyCode::Char(c) if !ctrl => {
                if let Some(s) = self.transcript_search.as_mut() {
                    s.query.push(c);
                }
                self.refresh_search_matches();
            }
            _ => {}
        }
        Vec::new()
    }

    fn refresh_search_matches(&mut self) {
        let query = match self.transcript_search.as_ref() {
            Some(s) => s.query.trim().to_ascii_lowercase(),
            None => return,
        };
        if query.is_empty() {
            if let Some(s) = self.transcript_search.as_mut() {
                s.matches.clear();
                s.current = 0;
            }
            return;
        }
        let width = crate::draw::last_transcript_area()
            .map(|r| (r.width as usize).saturating_sub(4).max(8))
            .unwrap_or(80);
        let lines = crate::draw::transcript_lines(self, width);
        let matches: Vec<usize> = lines
            .iter()
            .enumerate()
            .filter_map(|(i, l)| l.text.to_ascii_lowercase().contains(&query).then_some(i))
            .collect();
        let total = lines.len();
        if let Some(s) = self.transcript_search.as_mut() {
            s.matches = matches;
            s.current = s.matches.len().saturating_sub(1);
        }
        self.jump_to_search_match(total);
    }

    fn step_search_match(&mut self, dir: isize) {
        let len = self
            .transcript_search
            .as_ref()
            .map(|s| s.matches.len())
            .unwrap_or(0);
        if len == 0 {
            return;
        }
        if let Some(s) = self.transcript_search.as_mut() {
            if dir >= 0 {
                s.current = (s.current + 1) % len;
            } else {
                s.current = if s.current == 0 { len - 1 } else { s.current - 1 };
            }
        }
        let width = crate::draw::last_transcript_area()
            .map(|r| (r.width as usize).saturating_sub(4).max(8))
            .unwrap_or(80);
        let total = crate::draw::transcript_lines(self, width).len();
        self.jump_to_search_match(total);
    }

    fn jump_to_search_match(&mut self, total_lines: usize) {
        let Some(target_line) = self
            .transcript_search
            .as_ref()
            .and_then(|s| s.matches.get(s.current).copied())
        else {
            return;
        };
        let vh = crate::draw::last_transcript_area()
            .map(|r| r.height as usize)
            .unwrap_or(24);
        let max_scroll = total_lines.saturating_sub(vh);
        let desired_start = target_line.saturating_sub(vh / 3);
        let desired_scroll = max_scroll.saturating_sub(desired_start).min(max_scroll);
        self.scroll_target = desired_scroll as f64;
        self.scroll_pos = desired_scroll as f64;
        self.scroll = desired_scroll;
        self.follow = desired_scroll == 0;
        if self.follow {
            self.unread_lines = 0;
        }
    }

    /// On macOS, extract a clipboard screenshot (if present) to a temp PNG and
    /// insert its path into the composer for vision models to read.
    fn attach_clipboard_image(&mut self) {
        #[cfg(target_os = "macos")]
        {
            let tmp_dir = porcupine_core::Config::resolve_home_dir().join("tmp");
            let _ = std::fs::create_dir_all(&tmp_dir);
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            let out_path = tmp_dir.join(format!("clip-{ts}.png"));
            let script = format!(
                "try\n\
                   set imgData to the clipboard as «class PNGf»\n\
                   set outFile to open for access POSIX file \"{}\" with write permission\n\
                   write imgData to outFile\n\
                   close access outFile\n\
                   return \"ok\"\n\
                 on error\n\
                   return \"no\"\n\
                 end try",
                out_path.display()
            );
            let ok = std::process::Command::new("osascript")
                .args(["-e", &script])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "ok")
                .unwrap_or(false);
            if ok && out_path.exists() {
                let p = out_path.display().to_string();
                let insert = if self.input.is_empty() || self.input.ends_with(' ') {
                    format!("{p} ")
                } else {
                    format!(" {p} ")
                };
                self.push_undo();
                let at = self.cursor.min(self.input.len());
                self.input.insert_str(at, &insert);
                self.cursor = at + insert.len();
                self.set_toast("attached clipboard image");
            } else {
                let _ = std::fs::remove_file(&out_path);
                self.set_toast("no image in clipboard");
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.set_toast("paste an image path to attach");
        }
    }

    /// Compute the effective scroll offset for a render pass with `total_lines`,
    /// pinning the user's visible lines in place when scrolled up (`!self.follow`)
    /// and new output arrives at the bottom.
    pub(crate) fn resolve_pinned_scroll(&self, total_lines: usize) -> usize {
        let prev = self.prev_total_lines.get();
        let already = self.pending_scroll_pin.get();
        if self.follow || prev == 0 || total_lines <= prev {
            self.prev_total_lines.set(total_lines);
            return self.scroll.saturating_add(already);
        }
        let delta = total_lines - prev;
        self.prev_total_lines.set(total_lines);
        let next_pin = already.saturating_add(delta);
        self.pending_scroll_pin.set(next_pin);
        self.scroll.saturating_add(next_pin)
    }

    /// Commit any viewport-pinning scroll delta recorded during the last draw
    /// into `self.scroll`, `scroll_pos`, and `scroll_target`.
    pub fn commit_scroll_pin(&mut self) {
        let delta = self.pending_scroll_pin.replace(0);
        if delta > 0 && !self.follow {
            self.scroll = self.scroll.saturating_add(delta);
            self.scroll_pos += delta as f64;
            self.scroll_target += delta as f64;
        }
    }

    /// Force the working LED on/off (e.g. when the runtime starts a turn before
    /// the first event arrives).
    pub fn set_working(&mut self, working: bool) {
        if working {
            if !self.working {
                self.turn_started = Some(Instant::now());
                self.elapsed_secs = 0;
            }
            self.working = true;
        } else {
            self.working = false;
            self.turn_started = None;
            self.elapsed_secs = 0;
            self.stream_active = false;
        }
    }

    // ------------------------------------------------------------------
    // Plan / subagents
    // ------------------------------------------------------------------

    pub fn set_plan(&mut self, plan: Option<PlanRecord>) {
        self.plan = plan;
    }

    pub fn plan(&self) -> Option<&PlanRecord> {
        self.plan.as_ref()
    }

    pub fn set_subagents(&mut self, runs: Vec<SubagentRunInfo>) {
        self.subagents = runs;
    }

    pub fn subagents(&self) -> &[SubagentRunInfo] {
        &self.subagents
    }

    fn upsert_subagent(&mut self, run: SubagentRunInfo) {
        if let Some(existing) = self.subagents.iter_mut().find(|r| r.id == run.id) {
            *existing = run;
        } else {
            self.subagents.push(run);
        }
    }

    // ------------------------------------------------------------------
    // HUD configuration
    // ------------------------------------------------------------------

    pub fn set_hud_mode(&mut self, mode: HudMode) {
        self.hud_mode = mode;
        self.hud_toggled = false;
    }

    pub fn hud_mode(&self) -> HudMode {
        self.hud_mode
    }

    pub fn set_mode(&mut self, mode: InteractionMode) {
        self.options.mode = mode;
    }

    pub fn set_model(&mut self, model_label: &str, thinking: ThinkingLevel) {
        self.options.model_label = model_label.to_string();
        self.options.thinking_level = thinking;
    }

    pub fn set_cwd(&mut self, cwd: PathBuf, git_branch: Option<String>) {
        self.options.cwd = cwd;
        self.options.git_branch = git_branch;
    }

    /// Store usage/context/cost. `context_tokens` is the prompt-side estimate.
    pub fn set_usage(
        &mut self,
        usage: Usage,
        context_tokens: u64,
        context_window: u64,
        cost_usd: f64,
    ) {
        self.usage = usage;
        self.context_tokens = context_tokens;
        if context_window > 0 {
            self.context_window = context_window;
        }
        self.cost_usd = cost_usd;
    }

    pub fn set_context_window(&mut self, window: u64) {
        if window > 0 {
            self.context_window = window;
        }
    }

    // ------------------------------------------------------------------
    // Input
    // ------------------------------------------------------------------

    /// Current composer buffer contents.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// Replace the composer contents and move the cursor to the end.
    pub fn set_input(&mut self, text: &str) {
        self.push_undo();
        self.input = sanitize(text);
        self.cursor = self.input.len();
        self.selection_anchor = None;
        self.history_nav = None;
        self.refresh_popup();
    }

    /// Handle a bracketed paste: insert `text` at the cursor, replacing the
    /// active selection when there is one. `\r\n` and lone `\r` normalize to
    /// `\n`. Called by the host event loop on `crossterm::event::Event::Paste`.
    pub fn handle_paste(&mut self, text: &str) {
        // The `ask_question` modal owns pasted text too.
        if self.ask_question_open() {
            self.handle_ask_paste(text);
            return;
        }
        // A modal owns the input when open (masked key field / filter).
        if let Some(modal) = self.modal.as_mut() {
            modal.picker.handle_paste(text);
            return;
        }
        let normalized = normalize_paste(text);
        if normalized.is_empty() {
            return;
        }
        // Detect macOS drag-and-drop image paths (strip shell-escaped spaces/quotes).
        let unescaped = unescape_dropped_path(&normalized);
        let to_insert = if is_existing_image_path(&unescaped) {
            if let Some(fname) = std::path::Path::new(&unescaped)
                .file_name()
                .and_then(|n| n.to_str())
            {
                self.set_toast(format!("attached image: {fname}"));
            }
            unescaped
        } else {
            normalized
        };
        if self.selection_range().is_some() {
            self.delete_selection();
        } else {
            self.push_undo();
        }
        let at = self.cursor.min(self.input.len());
        self.input.insert_str(at, &to_insert);
        self.cursor = at + to_insert.len();
        self.selection_anchor = None;
        self.refresh_popup();
    }

    pub fn input_text(&self) -> &str {
        &self.input
    }

    /// Ordered byte range `(start, end)` of the active editor selection, if any.
    pub fn selection_range(&self) -> Option<(usize, usize)> {
        let anchor = self.selection_anchor?;
        let a = anchor.min(self.input.len());
        let b = self.cursor.min(self.input.len());
        if a == b {
            None
        } else {
            Some((a.min(b), a.max(b)))
        }
    }

    /// The text last copied out of the composer (`Cmd+C` / `Ctrl+Shift+C`).
    pub fn clipboard_text(&self) -> Option<&str> {
        self.clipboard.as_deref()
    }

    /// Enable or disable the system-clipboard side effect of `Cmd+C` /
    /// `Ctrl+Shift+C`. The internal buffer is always updated; tests disable
    /// the system write so they never touch the developer's clipboard.
    pub fn set_system_clipboard_enabled(&mut self, enabled: bool) {
        self.system_clipboard_enabled = enabled;
    }

    /// `true` when copying also writes the system clipboard.
    pub fn system_clipboard_enabled(&self) -> bool {
        self.system_clipboard_enabled
    }

    /// Copy the active editor selection (if any) into the internal clipboard
    /// buffer and, when enabled, the system clipboard. Pushes a notice so the
    /// user sees what happened. A no-op without a selection.
    ///
    /// Returns `true` when something was copied.
    pub fn copy_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            return false;
        };
        let text = self.input[start..end].to_string();
        if text.is_empty() {
            return false;
        }
        self.clipboard = Some(text.clone());
        let chars = text.chars().count();
        // Two notice shapes only: `copied N chars` when the system clipboard
        // accepted the text, and the buffer-fallback line otherwise. A host or
        // test that disabled the system write ([`Self::set_system_clipboard_enabled`])
        // takes the same buffer-fallback path.
        let notice = if self.system_clipboard_enabled {
            match system_clipboard_write(&text) {
                Ok(_) => format!("copied {chars} chars"),
                Err(_) => {
                    format!("copied {chars} chars (system clipboard unavailable; kept in buffer)")
                }
            }
        } else {
            format!("copied {chars} chars (system clipboard unavailable; kept in buffer)")
        };
        self.push_notice(&notice);
        true
    }

    /// Arm a transient footer toast (auto-expires after 1.5 s).
    pub fn set_toast(&mut self, text: impl Into<String>) {
        self.toast = Some(crate::hyperlinks::Toast::new(text));
    }

    /// Active toast text (None once expired).
    pub fn toast_text(&self) -> Option<&str> {
        self.toast
            .as_ref()
            .filter(|t| !t.is_expired(std::time::Instant::now()))
            .map(|t| t.text.as_str())
    }

    /// Number of transcript updates that arrived while scrolled up.
    pub fn unread_lines(&self) -> usize {
        self.unread_lines
    }

    /// Current drag selection over the visible transcript.
    pub fn transcript_selection(&self) -> &crate::selection::TranscriptSelection {
        &self.transcript_selection
    }

    /// Copy `text` into the internal clipboard buffer and (when enabled) the
    /// system clipboard; arms a `copied N chars` toast. Returns true when the
    /// internal buffer was updated.
    pub(crate) fn copy_text_to_clipboard(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        self.clipboard = Some(text.to_string());
        let chars = text.chars().count();
        if self.system_clipboard_enabled {
            match system_clipboard_write(text) {
                Ok(_) => self.set_toast(format!("copied {chars} chars")),
                Err(_) => self.set_toast(format!(
                    "copied {chars} chars (system clipboard unavailable; kept in buffer)"
                )),
            }
        } else {
            self.set_toast(format!("copied {chars} chars"));
        }
        true
    }

    fn push_undo(&mut self) {
        let snap = (self.input.clone(), self.cursor);
        if self.undo_stack.last() != Some(&snap) {
            self.undo_stack.push(snap);
            if self.undo_stack.len() > 100 {
                self.undo_stack.remove(0);
            }
            self.redo_stack.clear();
        }
    }

    fn undo(&mut self) {
        if let Some((prev_text, prev_cursor)) = self.undo_stack.pop() {
            self.redo_stack.push((self.input.clone(), self.cursor));
            self.input = prev_text;
            self.cursor = prev_cursor.min(self.input.len());
            self.selection_anchor = None;
            self.refresh_popup();
        }
    }

    fn redo(&mut self) {
        if let Some((next_text, next_cursor)) = self.redo_stack.pop() {
            self.undo_stack.push((self.input.clone(), self.cursor));
            self.input = next_text;
            self.cursor = next_cursor.min(self.input.len());
            self.selection_anchor = None;
            self.refresh_popup();
        }
    }

    fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection_range() else {
            self.selection_anchor = None;
            return false;
        };
        self.push_undo();
        self.input.replace_range(start..end, "");
        self.cursor = start;
        self.selection_anchor = None;
        self.refresh_popup();
        true
    }

    fn move_cursor_to(&mut self, target: usize, extend_selection: bool) {
        let clamped = target.min(self.input.len());
        if extend_selection {
            if self.selection_anchor.is_none() {
                self.selection_anchor = Some(self.cursor);
            }
            self.cursor = clamped;
            if self.selection_anchor == Some(self.cursor) {
                self.selection_anchor = None;
            }
        } else {
            self.selection_anchor = None;
            self.cursor = clamped;
        }
    }

    fn select_all(&mut self) {
        if !self.input.is_empty() {
            self.selection_anchor = Some(0);
            self.cursor = self.input.len();
        }
    }

    fn delete_word_backward(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let cut = prev_word_boundary(&self.input, self.cursor);
        self.input.replace_range(cut..self.cursor, "");
        self.cursor = cut;
        self.refresh_popup();
    }

    fn delete_word_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor >= self.input.len() {
            return;
        }
        self.push_undo();
        let cut = next_word_boundary(&self.input, self.cursor);
        self.input.replace_range(self.cursor..cut, "");
        self.refresh_popup();
    }

    fn delete_to_line_start(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let start = self.input[..self.cursor]
            .rfind('\n')
            .map(|i| i + 1)
            .unwrap_or(0);
        let cut = if start == self.cursor { 0 } else { start };
        self.input.replace_range(cut..self.cursor, "");
        self.cursor = cut;
        self.refresh_popup();
    }

    /// Ctrl+K: kill the active selection, or from the cursor to the end of the
    /// current line, pushing the killed text onto the kill ring. With the
    /// cursor at the end of a line the newline is killed instead (joining the
    /// next line); at the very end of the buffer it is a no-op.
    fn kill_to_line_end(&mut self) {
        if let Some((start, end)) = self.selection_range() {
            let killed = self.input[start..end].to_string();
            if killed.is_empty() {
                return;
            }
            self.push_undo();
            self.input.replace_range(start..end, "");
            self.cursor = start;
            self.selection_anchor = None;
            self.remember_kill(killed);
            self.refresh_popup();
            return;
        }
        let start = self.cursor.min(self.input.len());
        let line_end = self.input[start..]
            .find('\n')
            .map(|i| start + i)
            .unwrap_or(self.input.len());
        // At the end of a line, kill the line break so the lines join.
        let end = if line_end == start && start < self.input.len() {
            start + 1
        } else {
            line_end
        };
        if end <= start {
            return;
        }
        let killed = self.input[start..end].to_string();
        if killed.is_empty() {
            return;
        }
        self.push_undo();
        self.input.replace_range(start..end, "");
        self.selection_anchor = None;
        self.remember_kill(killed);
        self.refresh_popup();
    }

    /// Ctrl+Y: yank the most recent kill at the cursor. Undoable, and the kill
    /// buffer survives so repeated Ctrl+Y yanks the same text again.
    fn yank(&mut self) {
        let Some(text) = self.kill_ring.last().cloned() else {
            return;
        };
        if text.is_empty() {
            return;
        }
        self.push_undo();
        let at = self.cursor.min(self.input.len());
        self.input.insert_str(at, &text);
        self.cursor = at + text.len();
        self.selection_anchor = None;
        self.refresh_popup();
    }

    /// Push `text` onto the kill ring (bounded to the last [`KILL_RING_CAP`]
    /// kills).
    fn remember_kill(&mut self, text: String) {
        if text.is_empty() {
            return;
        }
        self.kill_ring.push(text);
        if self.kill_ring.len() > KILL_RING_CAP {
            let overflow = self.kill_ring.len() - KILL_RING_CAP;
            self.kill_ring.drain(0..overflow);
        }
    }

    /// Feed the workspace file list used by `@file` completion.
    pub fn set_workspace_files(&mut self, files: Vec<String>) {
        self.workspace_files = files;
        self.refresh_popup();
    }

    /// Scan `root` for workspace files and replace the `@file` completion list.
    /// Returns the number of indexed files.
    pub fn rescan_workspace_files(&mut self, root: &std::path::Path) -> usize {
        let files = crate::at_files::scan_workspace_files(root);
        let count = files.len();
        self.set_workspace_files(files);
        count
    }

    /// Number of workspace files indexed for `@file` completion.
    pub fn workspace_file_count(&self) -> usize {
        self.workspace_files.len()
    }

    fn refresh_popup(&mut self) {
        // An active `@token` under the caret gets the `@file` popup.
        if let Some((start, end, query)) =
            crate::at_files::extract_at_query(&self.input, self.cursor)
        {
            let files = crate::at_files::match_files(&self.workspace_files, &query, 50);
            if files.is_empty() {
                self.popup = None;
                return;
            }
            let keep = match &self.popup {
                Some(p) if p.kind == PopupKind::File && p.span == Some((start, end)) => p.selected,
                _ => 0,
            };
            let selected = keep.min(files.len() - 1);
            self.popup = Some(Popup {
                kind: PopupKind::File,
                candidates: Vec::new(),
                files,
                span: Some((start, end)),
                selected,
            });
            return;
        }
        let candidates = autocomplete_matches(&self.input);
        if candidates.is_empty() {
            self.popup = None;
            return;
        }
        let keep = match &self.popup {
            Some(p) if p.kind == PopupKind::Slash => p.selected,
            _ => 0,
        };
        let selected = keep.min(candidates.len() - 1);
        self.popup = Some(Popup {
            kind: PopupKind::Slash,
            candidates,
            files: Vec::new(),
            span: None,
            selected,
        });
    }

    fn insert_char(&mut self, c: char) {
        if self.selection_range().is_some() {
            self.delete_selection();
        } else {
            self.push_undo();
        }
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.refresh_popup();
    }

    fn insert_newline(&mut self) {
        if self.selection_range().is_some() {
            self.delete_selection();
        } else {
            self.push_undo();
        }
        self.input.insert(self.cursor, '\n');
        self.cursor += 1;
        self.popup = None;
    }

    fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let prev = prev_boundary(&self.input, self.cursor);
        self.input.replace_range(prev..self.cursor, "");
        self.cursor = prev;
        self.refresh_popup();
    }

    fn delete_forward(&mut self) {
        if self.delete_selection() {
            return;
        }
        if self.cursor >= self.input.len() {
            return;
        }
        self.push_undo();
        let next = next_boundary(&self.input, self.cursor);
        self.input.replace_range(self.cursor..next, "");
        self.refresh_popup();
    }

    fn move_cursor(&mut self, delta: i32) {
        // Vertical/line movement inside a multi-line composer.
        if self.input.contains('\n') {
            let before = &self.input[..self.cursor];
            let col = textwrap::width(before.rsplit('\n').next().unwrap_or(""));
            if delta < 0 {
                let Some(nl) = before.rfind('\n') else {
                    self.cursor = 0;
                    return;
                };
                let line_start = self.input[..nl].rfind('\n').map(|i| i + 1).unwrap_or(0);
                let target = &self.input[line_start..nl];
                self.cursor = line_start + index_for_col(target, col);
                return;
            }
            let rest = &self.input[self.cursor..];
            let Some(nl) = rest.find('\n') else {
                self.cursor = self.input.len();
                return;
            };
            let line_start = self.cursor + nl + 1;
            let line_end = self.input[line_start..]
                .find('\n')
                .map(|i| line_start + i)
                .unwrap_or(self.input.len());
            let target = &self.input[line_start..line_end];
            self.cursor = line_start + index_for_col(target, col);
            return;
        }
        if delta < 0 {
            self.cursor = prev_boundary(&self.input, self.cursor);
        } else {
            self.cursor = next_boundary(&self.input, self.cursor);
        }
    }

    fn accept_autocomplete(&mut self) -> bool {
        let Some(popup) = self.popup.clone() else {
            return false;
        };
        if popup.kind == PopupKind::File {
            let (Some(&(start, end)), Some(path)) =
                (popup.span.as_ref(), popup.files.get(popup.selected))
            else {
                return false;
            };
            if start > end || end > self.input.len() {
                return false;
            }
            self.push_undo();
            let replacement = format!("@{path} ");
            self.input.replace_range(start..end, &replacement);
            self.cursor = start + replacement.len();
            self.selection_anchor = None;
            self.popup = None;
            return true;
        }
        let Some(cmd) = popup.candidates.get(popup.selected) else {
            return false;
        };
        // "/" + command name, keeping any arguments the user already typed
        // after a slash-prefixed token.
        let full = format!("/{}", cmd.name);
        let args = self
            .input
            .trim_start()
            .strip_prefix('/')
            .and_then(|rest| rest.find(' ').map(|i| rest[i..].trim().to_string()))
            .unwrap_or_default();
        self.input = if args.is_empty() {
            full
        } else {
            format!("{full} {args}")
        };
        self.cursor = self.input.len();
        self.popup = None;
        true
    }

    fn move_popup(&mut self, delta: i32) {
        let Some(popup) = self.popup.as_mut() else {
            return;
        };
        let len = popup.len() as i32;
        if len == 0 {
            return;
        }
        let mut sel = popup.selected as i32 + delta;
        if sel < 0 {
            sel = len - 1;
        } else if sel >= len {
            sel = 0;
        }
        popup.selected = sel as usize;
    }

    fn close_popup(&mut self) -> bool {
        let had = self.popup.is_some();
        self.popup = None;
        had
    }

    // ------------------------------------------------------------------
    // Modal picker host data
    // ------------------------------------------------------------------

    /// Inject the model list shown by `/model` (host-owned catalog).
    pub fn set_model_choices(&mut self, choices: Vec<ModelChoice>) {
        self.model_choices = choices;
        let items = self.model_items();
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Model {
                modal.picker.set_items(items);
            }
        }
    }

    /// Inject the session list shown by `/resume` (host-owned store).
    pub fn set_session_choices(&mut self, choices: Vec<SessionChoice>) {
        self.session_choices = choices;
        let items = session_items(&self.session_choices);
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Resume {
                modal.picker.set_items(items);
            }
        }
    }

    /// Inject the provider list shown by `/login`.
    pub fn set_login_choices(&mut self, choices: Vec<ProviderChoice>) {
        self.login_choices = choices;
        let items = provider_items(&self.login_choices);
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Login {
                modal.picker.set_items(items);
            }
        }
    }

    /// Inject the session tree shown by `/tree` (host-owned store, already in
    /// depth-first display order).
    pub fn set_tree_choices(&mut self, choices: Vec<TreeChoice>) {
        self.tree_choices = choices;
        let items = tree_items(&self.tree_choices);
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Tree {
                modal.picker.set_items(items);
            }
        }
    }

    /// Inject the `"provider/model"` refs pre-checked in `/scoped-models`.
    /// An empty list means "all models allowed" (nothing pre-checked).
    pub fn set_scoped_models(&mut self, models: Vec<String>) {
        self.scoped_models = models;
        let items = self.scoped_model_items();
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::ScopedModels {
                modal.picker.set_items(items);
                let checked = self.scoped_models.clone();
                modal.picker.set_checked(&checked);
            }
        }
    }

    /// `true` while the `ask_question` modal is waiting for an answer.
    pub fn ask_question_open(&self) -> bool {
        self.modal
            .as_ref()
            .map(|m| m.kind == ModalKind::Ask && m.ask.is_some())
            .unwrap_or(false)
    }

    /// Open (or replace) the interactive `ask_question` modal for tool call
    /// `id`. Only one ask modal exists at a time: a second call while one is
    /// open replaces the pending question.
    pub fn open_ask_question(
        &mut self,
        id: String,
        question: String,
        options: Vec<String>,
        allow_free_text: bool,
    ) {
        let cleaned: Vec<String> = options
            .into_iter()
            .map(|o| sanitize(&o).trim().to_string())
            .filter(|o| !o.is_empty())
            .collect();
        let free_text = allow_free_text || cleaned.is_empty();
        let ask = AskModal {
            id,
            question: sanitize(&question).trim().to_string(),
            typing: cleaned.is_empty(),
            options: cleaned,
            allow_free_text: free_text,
            selected: 0,
            input: InputField::new(),
        };
        // The ask modal renders and routes keys itself; the picker only keeps
        // `modal_title()` meaningful.
        let mut picker = Picker::new("Question", vec![PickerItem::new("ask", "ask")]);
        picker.hint = "↑/↓ move · Enter answer · Esc cancel".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::Ask,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: Some(ask),
            viewer: None,
        });
    }

    /// Open the full-screen scrollable markdown viewer overlay (mirrors TS
    /// `showMarkdownViewer`). Guards against stacking over an open dialog.
    pub fn open_markdown_viewer(
        &mut self,
        title: impl Into<String>,
        content: impl Into<String>,
        path: Option<String>,
    ) {
        if self.modal.is_some() {
            return;
        }
        let title_str = title.into();
        let mut picker = Picker::new(&title_str, vec![PickerItem::new("md", "md")]);
        picker.hint = "q / Esc close · ↑/↓/PgUp/PgDn scroll".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::MarkdownViewer,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: Some(crate::markdown_viewer::MarkdownViewerModal::new(
                title_str, content, path,
            )),
        });
    }

    /// Update the open markdown viewer's last rendered `(viewport_height, total_lines)`.
    pub(crate) fn update_viewer_metrics(&self, viewport_height: usize, total_lines: usize) {
        VIEWER_METRICS.with(|c| c.set((viewport_height, total_lines)));
    }

    /// Replace the rows rendered in the right-hand `◈ TASKS` section.
    pub fn set_sidebar_tasks(&mut self, tasks: Vec<SidebarTask>) {
        self.sidebar_tasks = tasks;
    }

    /// Rows currently shown in the right-hand `◈ TASKS` section.
    pub fn sidebar_tasks(&self) -> &[SidebarTask] {
        &self.sidebar_tasks
    }

    /// Update the active model's supported thinking levels. Clamps the active
    /// level into the new list if it is no longer supported.
    pub fn set_thinking_levels(&mut self, levels: Vec<String>) {
        let mut normalized: Vec<String> = levels
            .into_iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if normalized.is_empty() {
            normalized.push("off".to_string());
        }
        self.thinking_levels = normalized;
        if !self.thinking_levels.iter().any(|l| l == &self.thinking_level) {
            let fallback = self.thinking_levels[0].clone();
            self.set_thinking_level(&fallback);
        } else if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Thinking {
                modal
                    .picker
                    .set_items(thinking_items(&self.thinking_levels, &self.thinking_level));
            }
        }
    }

    /// Supported thinking levels for the active model.
    pub fn thinking_levels(&self) -> &[String] {
        &self.thinking_levels
    }

    /// Set the active thinking level name (`off`..`max`) so `/thinking` marks
    /// it with `●`.
    pub fn set_thinking_level(&mut self, level: &str) {
        self.thinking_level = level.trim().to_ascii_lowercase();
        if let Some(parsed) = ThinkingLevel::parse(&self.thinking_level) {
            self.options.thinking_level = parsed;
        }
        let items = thinking_items(&self.thinking_levels, &self.thinking_level);
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::Thinking {
                modal.picker.set_items(items);
            }
        }
    }

    /// `true` while a modal picker is open (the host may want to suppress
    /// its own key handling).
    pub fn modal_open(&self) -> bool {
        self.modal.is_some()
    }

    /// Title of the open modal, if any (for tests / host diagnostics).
    pub fn modal_title(&self) -> Option<&str> {
        self.modal.as_ref().map(|m| m.picker.title.as_str())
    }

    /// Push a workspace diff card (rendered with colored diff hunks and always
    /// shown expanded, regardless of Ctrl+O).
    pub fn push_diff(&mut self, text: &str) {
        self.blocks.push(Block {
            style: BlockStyle::Tool,
            text: text.to_string(),
            title: Some("diff".to_string()),
            call_id: None,
            live: false,
        });
        if self.blocks.len() > MAX_BLOCKS {
            let overflow = self.blocks.len() - MAX_BLOCKS;
            self.blocks.drain(0..overflow);
            self.scroll = self.scroll.saturating_sub(overflow);
        }
    }

    /// `true` while the composer autocomplete popup (slash or `@file`) is open.
    pub fn popup_open(&self) -> bool {
        self.popup.is_some()
    }

    /// Number of candidates in the open composer popup.
    pub fn popup_len(&self) -> usize {
        self.popup.as_ref().map(|p| p.len()).unwrap_or(0)
    }

    // ------------------------------------------------------------------
    // Modal picker plumbing
    // ------------------------------------------------------------------

    fn model_items(&self) -> Vec<PickerItem> {
        self.model_choices
            .iter()
            .map(|c| {
                let label = if c.label.is_empty() {
                    c.model.clone()
                } else {
                    c.label.clone()
                };
                let mut item = PickerItem::new(format!("{}::{}", c.provider, c.model), label)
                    .with_badge(format!("[{}]", c.provider));
                if let Some(badge) = &c.badge {
                    item = item.with_badge(format!("[{}] {}", c.provider, badge));
                }
                if let Some(window) = c.context_window {
                    item = item.with_detail(compact_tokens(window as u64));
                }
                if c.active {
                    item = item.with_marker("●");
                }
                item
            })
            .collect()
    }

    fn session_items(&self) -> Vec<PickerItem> {
        session_items(&self.session_choices)
    }

    fn thinking_items(&self) -> Vec<PickerItem> {
        thinking_items(&self.thinking_levels, &self.thinking_level)
    }

    fn theme_items() -> Vec<PickerItem> {
        let active = crate::theme::current().name;
        crate::theme::theme_names()
            .into_iter()
            .map(|name| {
                let mut item =
                    PickerItem::new(name, name).with_detail(crate::theme::theme_description(name));
                if name == active {
                    item = item.with_marker("●");
                }
                item
            })
            .collect()
    }

    fn provider_items(&self) -> Vec<PickerItem> {
        provider_items(&self.login_choices)
    }

    fn tree_items(&self) -> Vec<PickerItem> {
        tree_items(&self.tree_choices)
    }

    fn scoped_model_items(&self) -> Vec<PickerItem> {
        scoped_model_items(&self.model_choices)
    }

    /// Open the theme picker with live preview.
    fn open_theme_picker(&mut self) {
        let previous = crate::theme::current().name.to_string();
        let items = Self::theme_items();
        let active_idx = items
            .iter()
            .position(|it| it.id == previous)
            .unwrap_or(0);
        let mut picker = Picker::new("Theme", items);
        picker.selected = active_idx;
        picker.hint = "↑/↓ live preview · Enter apply · Esc revert".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::Theme,
            picker,
            previous_theme: Some(previous),
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn open_model_picker(&mut self) {
        let items = self.model_items();
        if items.is_empty() {
            self.push_notice("no models available (use /model <name> to set one directly)");
            return;
        }
        let active = self
            .model_choices
            .iter()
            .position(|c| c.active)
            .unwrap_or(0);
        let mut picker = Picker::new("Model", items);
        picker.hint = "type to filter · ↑/↓ move · Enter select · Esc cancel".to_string();
        // Start on the active model when one is marked (its visible index is
        // its index in the unfiltered list).
        picker.selected = active.min(picker.visible.len().saturating_sub(1));
        self.modal = Some(Modal {
            kind: ModalKind::Model,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn open_thinking_picker(&mut self) {
        let items = self.thinking_items();
        let active = self
            .thinking_levels
            .iter()
            .position(|l| l == &self.thinking_level)
            .unwrap_or(0);
        let mut picker = Picker::new("Thinking level", items);
        picker.hint = "↑/↓ move · Enter select · Esc cancel".to_string();
        picker.selected = active.min(picker.visible.len().saturating_sub(1));
        self.modal = Some(Modal {
            kind: ModalKind::Thinking,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn open_resume_picker(&mut self) {
        let items = self.session_items();
        if items.is_empty() {
            self.push_notice("no saved sessions to resume");
            return;
        }
        let mut picker = Picker::new("Resume session", items);
        picker.hint = "type to filter · ↑/↓ move · Enter resume · Esc cancel".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::Resume,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn open_login_picker(&mut self) {
        let items = self.provider_items();
        if items.is_empty() {
            self.push_notice("no providers available to log in");
            return;
        }
        let mut picker = Picker::new("Login · provider", items);
        picker.hint = "↑/↓ move · Enter select · Esc cancel".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::Login,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    /// Build the rows for the `/settings` modal from live TUI state.
    fn settings_items(&self) -> Vec<PickerItem> {
        vec![
            PickerItem::new("theme", "Theme")
                .with_detail(crate::theme::current().name.to_string())
                .with_badge("cycle"),
            PickerItem::new("hud_mode", "HUD mode")
                .with_detail(self.hud_mode.label().to_string().to_ascii_lowercase())
                .with_badge("cycle"),
            PickerItem::new("mode", "Mode")
                .with_detail(self.options.mode.label().to_string())
                .with_badge("cycle"),
            PickerItem::new("thinking_level", "Thinking")
                .with_detail(self.thinking_level.clone())
                .with_badge("cycle"),
            PickerItem::new("sandbox", "Sandbox")
                .with_detail(if self.setting_sandbox { "on" } else { "off" })
                .with_badge("toggle"),
            PickerItem::new("collapse_thinking", "Collapse thinking")
                .with_detail(if self.setting_collapse_thinking {
                    "on"
                } else {
                    "off"
                })
                .with_badge("toggle"),
            PickerItem::new("subagent_model", "Subagent model")
                .with_detail(
                    self.setting_subagent_model
                        .clone()
                        .unwrap_or_else(|| "not set".to_string()),
                )
                .with_badge("pick"),
            PickerItem::new("subagent_limit", "Subagent limit")
                .with_detail(self.setting_subagent_limit.to_string())
                .with_badge("cycle"),
            PickerItem::new("subagent_thinking", "Subagent thinking")
                .with_detail(
                    self.setting_subagent_thinking
                        .clone()
                        .unwrap_or_else(|| "inherit".to_string()),
                )
                .with_badge("cycle"),
        ]
    }

    /// Open the interactive `/settings` modal.
    fn open_settings_picker(&mut self) {
        self.show_settings_modal(Some("theme"));
    }

    /// Open the `/tree` session browser. Choices come pre-ordered from the
    /// host (depth-first); the hierarchy is drawn from `depth`/`parent_id`.
    fn open_tree_picker(&mut self) {
        let items = self.tree_items();
        if items.is_empty() {
            self.push_notice("no saved sessions to browse");
            return;
        }
        let active = self.tree_choices.iter().position(|c| c.active).unwrap_or(0);
        let mut picker = Picker::new("Session tree", items);
        picker.hint = "type to filter · ↑/↓ move · Enter switch · f fork · Esc cancel".to_string();
        picker.selected = active.min(picker.visible.len().saturating_sub(1));
        self.modal = Some(Modal {
            kind: ModalKind::Tree,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    /// Open the `/scoped-models` multi-select checklist over the model catalog.
    fn open_scoped_models_picker(&mut self) {
        let items = self.scoped_model_items();
        if items.is_empty() {
            self.push_notice("no models available (use /reload to refresh the catalog)");
            return;
        }
        let mut picker = Picker::new("Scoped models", items).into_multi(&self.scoped_models);
        picker.hint =
            "Space toggle · type to filter · ↑/↓ move · Enter apply · Esc cancel".to_string();
        self.modal = Some(Modal {
            kind: ModalKind::ScopedModels,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    /// Open the interactive `/plan` editor modal.
    pub fn open_plan_editor(&mut self) {
        self.show_plan_modal(None);
    }

    fn plan_modal_items(&self) -> Vec<PickerItem> {
        let mut items = Vec::new();
        if let Some(plan) = &self.plan {
            for (idx, step) in plan.steps.iter().enumerate() {
                let status_label = match step.status {
                    PlanStepStatus::Pending => "pending",
                    PlanStepStatus::Active => "active",
                    PlanStepStatus::Verifying => "verifying",
                    PlanStepStatus::Done => "done",
                    PlanStepStatus::Failed => "failed",
                    PlanStepStatus::Blocked => "blocked",
                    PlanStepStatus::Cancelled => "cancelled",
                    PlanStepStatus::Skipped => "skipped",
                };
                items.push(
                    PickerItem::new(format!("step:{}", idx), format!("{}. {}", idx + 1, step.text))
                        .with_marker(step.status.glyph())
                        .with_detail(status_label),
                );
            }
        }
        items.push(PickerItem::new("act:add", "+ Add step").with_detail("append"));
        items.push(
            PickerItem::new(
                "act:goal",
                if self.plan.is_some() {
                    "✎ Edit goal"
                } else {
                    "+ Set plan goal"
                },
            )
            .with_detail(
                self.plan
                    .as_ref()
                    .map(|p| p.goal.clone())
                    .unwrap_or_default(),
            ),
        );
        if self.plan.is_some() {
            items.push(PickerItem::new("act:clear", "✕ Clear plan"));
        }
        items
    }

    fn show_plan_modal(&mut self, select_id: Option<&str>) {
        let title = match &self.plan {
            Some(p) if !p.goal.is_empty() => format!("Plan · {}", p.goal),
            _ => "Plan editor".to_string(),
        };
        let mut picker = Picker::new(title, self.plan_modal_items());
        picker.hint = "Enter cycle/run · d delete step · Esc close".to_string();
        if let Some(id) = select_id {
            if let Some(idx) = picker.items.iter().position(|it| it.id == id) {
                picker.selected = idx;
            }
        }
        self.modal = Some(Modal {
            kind: ModalKind::Plan,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn apply_plan_pick(&mut self, id: &str, out: &mut Vec<TuiIntent>) {
        if let Some(idx_str) = id.strip_prefix("step:") {
            if let (Ok(idx), Some(plan)) = (idx_str.parse::<usize>(), self.plan.as_mut()) {
                if let Some(step) = plan.steps.get_mut(idx) {
                    step.status = match step.status {
                        PlanStepStatus::Pending => PlanStepStatus::Active,
                        PlanStepStatus::Active => PlanStepStatus::Done,
                        PlanStepStatus::Done => PlanStepStatus::Skipped,
                        _ => PlanStepStatus::Pending,
                    };
                    plan.revision = plan.revision.saturating_add(1);
                    plan.updated_at = chrono::Utc::now();
                    out.push(TuiIntent::UpdatePlan(self.plan.clone()));
                }
            }
            self.show_plan_modal(Some(id));
            return;
        }
        match id {
            "act:add" => {
                if let Some(modal) = self.modal.as_mut() {
                    modal.picker.first_pick = Some("act:add".to_string());
                    modal.picker.second_input = InputField::new();
                    modal.picker.second = Some(SecondStep {
                        title: "Plan · Add step".to_string(),
                        items: Vec::new(),
                        prompt: "Step description:".to_string(),
                        masked: false,
                    });
                }
            }
            "act:goal" => {
                let current = self
                    .plan
                    .as_ref()
                    .map(|p| p.goal.clone())
                    .unwrap_or_default();
                if let Some(modal) = self.modal.as_mut() {
                    modal.picker.first_pick = Some("act:goal".to_string());
                    let mut field = InputField::new();
                    field.text = current;
                    field.cursor = field.text.len();
                    modal.picker.second_input = field;
                    modal.picker.second = Some(SecondStep {
                        title: "Plan · Goal".to_string(),
                        items: Vec::new(),
                        prompt: "Plan goal:".to_string(),
                        masked: false,
                    });
                }
            }
            "act:clear" => {
                self.plan = None;
                out.push(TuiIntent::UpdatePlan(None));
                self.show_plan_modal(None);
            }
            _ => {}
        }
    }

    fn apply_plan_second_step(&mut self, first: &str, input: String, out: &mut Vec<TuiIntent>) {
        let text = input.trim().to_string();
        if text.is_empty() {
            self.show_plan_modal(Some(first));
            return;
        }
        match first {
            "act:add" => {
                let plan = self
                    .plan
                    .get_or_insert_with(|| PlanRecord::new("Plan", "", &[]));
                let next_id = (plan.steps.len() + 1).to_string();
                plan.steps.push(PlanStep::new(next_id, text));
                plan.revision = plan.revision.saturating_add(1);
                plan.updated_at = chrono::Utc::now();
                let new_sel = format!("step:{}", plan.steps.len().saturating_sub(1));
                out.push(TuiIntent::UpdatePlan(self.plan.clone()));
                self.show_plan_modal(Some(&new_sel));
            }
            "act:goal" => {
                if let Some(plan) = self.plan.as_mut() {
                    plan.goal = text;
                    plan.revision = plan.revision.saturating_add(1);
                    plan.updated_at = chrono::Utc::now();
                } else {
                    self.plan = Some(PlanRecord::new(text, "", &[]));
                }
                out.push(TuiIntent::UpdatePlan(self.plan.clone()));
                self.show_plan_modal(Some("act:goal"));
            }
            _ => self.show_plan_modal(None),
        }
    }

    /// (Re)build the `/settings` modal, optionally keeping a row selected.
    fn show_settings_modal(&mut self, select_id: Option<&str>) {
        let items = self.settings_items();
        let mut picker = Picker::new("Settings", items);
        picker.hint = "↑/↓ move · Enter cycle/toggle · Esc close".to_string();
        if let Some(id) = select_id {
            if let Some(idx) = picker.items.iter().position(|it| it.id == id) {
                picker.selected = idx;
            }
        }
        self.modal = Some(Modal {
            kind: ModalKind::Settings,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    fn open_subagent_model_picker(&mut self) {
        let mut items = Vec::with_capacity(self.model_choices.len() + 1);
        let mut inherit = PickerItem::new("__none__", "not set (inherit active model)")
            .with_badge("[default]");
        if self.setting_subagent_model.is_none() {
            inherit = inherit.with_marker("●");
        }
        items.push(inherit);
        for c in &self.model_choices {
            let full = format!("{}/{}", c.provider, c.model);
            let label = if c.label.is_empty() {
                c.model.clone()
            } else {
                c.label.clone()
            };
            let mut item = PickerItem::new(full.clone(), label)
                .with_badge(format!("[{}]", c.provider));
            if let Some(window) = c.context_window {
                item = item.with_detail(compact_tokens(window as u64));
            }
            if self.setting_subagent_model.as_deref() == Some(full.as_str()) {
                item = item.with_marker("●");
            }
            items.push(item);
        }
        let active = self
            .setting_subagent_model
            .as_deref()
            .and_then(|cur| items.iter().position(|it| it.id == cur))
            .unwrap_or(0);
        let mut picker = Picker::new("Subagent model", items);
        picker.hint = "type to filter · ↑/↓ move · Enter select · Esc cancel".to_string();
        picker.selected = active.min(picker.visible.len().saturating_sub(1));
        self.modal = Some(Modal {
            kind: ModalKind::SubagentModel,
            picker,
            previous_theme: None,
            login_provider: None,
            login_api_key: false,
            ask: None,
            viewer: None,
        });
    }

    /// Cycle or toggle one `/settings` row, emit the change, keep the modal open.
    fn apply_setting_pick(&mut self, id: &str, out: &mut Vec<TuiIntent>) {
        match id {
            "theme" => {
                let names = crate::theme::theme_names();
                if !names.is_empty() {
                    let current = crate::theme::current().name.to_string();
                    let idx = names.iter().position(|n| *n == current).unwrap_or(0);
                    let next = names[(idx + 1) % names.len()].to_string();
                    crate::theme::set_theme(&next);
                    out.push(TuiIntent::SettingChanged(SettingChange::Theme(next)));
                }
            }
            "hud_mode" => {
                let next = self.hud_mode.cycle();
                self.set_hud_mode(next);
                out.push(TuiIntent::SettingChanged(SettingChange::HudMode(
                    next.label().to_string().to_ascii_lowercase(),
                )));
            }
            "mode" => {
                self.cycle_mode(out);
            }
            "thinking_level" => {
                self.cycle_thinking_level(out);
            }
            "sandbox" => {
                self.setting_sandbox = !self.setting_sandbox;
                out.push(TuiIntent::SettingChanged(SettingChange::Sandbox(
                    self.setting_sandbox,
                )));
            }
            "collapse_thinking" => {
                self.setting_collapse_thinking = !self.setting_collapse_thinking;
                self.thinking_expanded = !self.setting_collapse_thinking;
                out.push(TuiIntent::SettingChanged(SettingChange::CollapseThinking(
                    self.setting_collapse_thinking,
                )));
            }
            "subagent_model" => {
                self.open_subagent_model_picker();
                return;
            }
            "subagent_limit" => {
                const STEPS: &[usize] = &[1, 2, 3, 4, 6, 8, 12];
                let next = STEPS
                    .iter()
                    .copied()
                    .find(|&n| n > self.setting_subagent_limit)
                    .unwrap_or(STEPS[0]);
                self.set_subagent_limit(next);
                out.push(TuiIntent::SettingChanged(SettingChange::SubagentLimit(
                    next,
                )));
            }
            "subagent_thinking" => {
                const LEVELS: &[Option<&str>] = &[
                    None,
                    Some("off"),
                    Some("low"),
                    Some("medium"),
                    Some("high"),
                    Some("xhigh"),
                    Some("max"),
                ];
                let cur_idx = LEVELS
                    .iter()
                    .position(|lvl| *lvl == self.setting_subagent_thinking.as_deref())
                    .unwrap_or(0);
                let next = LEVELS[(cur_idx + 1) % LEVELS.len()].map(str::to_string);
                self.set_subagent_thinking(next.clone());
                out.push(TuiIntent::SettingChanged(SettingChange::SubagentThinking(
                    next,
                )));
            }
            _ => {}
        }
        self.show_settings_modal(Some(id));
    }

    /// Route a key press to the open modal. Returns the intents to emit.
    fn handle_modal_key(&mut self, key: KeyEvent) -> Vec<TuiIntent> {
        let mut out = Vec::new();
        let Some(modal) = self.modal.as_ref() else {
            return out;
        };
        // The `ask_question` modal owns every key while it is open.
        if modal.kind == ModalKind::Ask {
            return self.handle_ask_key(key);
        }
        // The full-screen markdown viewer owns every key while open.
        if modal.kind == ModalKind::MarkdownViewer {
            let (vh, tl) = VIEWER_METRICS.with(std::cell::Cell::get);
            let close = if let Some(viewer) = self.modal.as_mut().and_then(|m| m.viewer.as_mut()) {
                if vh > 0 {
                    viewer.viewport_height = vh;
                    viewer.total_lines = tl;
                }
                viewer.handle_key(key) == crate::markdown_viewer::ViewerAction::Close
            } else {
                true
            };
            if close {
                self.modal = None;
            }
            return out;
        }
        // `/plan`: `d` deletes the highlighted step when not typing in step 2 or filter.
        if modal.kind == ModalKind::Plan
            && !modal.picker.in_second_step()
            && modal.picker.query.is_empty()
            && key.code == KeyCode::Char('d')
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            let selected_step = modal
                .picker
                .selected_item()
                .and_then(|it| it.id.strip_prefix("step:"))
                .and_then(|s| s.parse::<usize>().ok());
            if let (Some(idx), Some(plan)) = (selected_step, self.plan.as_mut()) {
                if idx < plan.steps.len() {
                    plan.steps.remove(idx);
                    plan.revision = plan.revision.saturating_add(1);
                    plan.updated_at = chrono::Utc::now();
                    let next_id = if plan.steps.is_empty() {
                        None
                    } else {
                        Some(format!("step:{}", idx.min(plan.steps.len() - 1)))
                    };
                    let updated = self.plan.clone();
                    out.push(TuiIntent::UpdatePlan(updated));
                    self.show_plan_modal(next_id.as_deref());
                }
            }
            return out;
        }
        // `/tree`: `f` forks the highlighted session instead of switching.
        if modal.kind == ModalKind::Tree
            && key.code == KeyCode::Char('f')
            && !key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
        {
            if let Some(item) = modal.picker.selected_item() {
                let id = item.id.clone();
                self.modal = None;
                out.push(TuiIntent::ForkSession {
                    id,
                    at_entry_id: None,
                });
            }
            return out;
        }
        let checked_ids = self
            .modal
            .as_ref()
            .filter(|m| m.kind == ModalKind::ScopedModels)
            .map(|m| m.picker.checked_ids())
            .unwrap_or_default();
        let Some(modal) = self.modal.as_mut() else {
            return out;
        };
        let kind = modal.kind;
        let (outcome, selection_changed) = modal.picker.handle_key(key);

        // Live preview while arrowing the theme list.
        if kind == ModalKind::Theme && selection_changed && !modal.picker.in_second_step() {
            if let Some(item) = modal.picker.selected_item() {
                crate::theme::set_theme(&item.id);
            }
        }

        match outcome {
            PickOutcome::None => {}
            PickOutcome::Cancelled => {
                let previous = modal.previous_theme.clone();
                self.modal = None;
                if kind == ModalKind::Theme {
                    if let Some(prev) = previous {
                        crate::theme::set_theme(&prev);
                    }
                }
            }
            PickOutcome::SteppedBack => {
                // Esc in step 2 returns to the step-1 list.
                if kind == ModalKind::Login {
                    if let Some(m) = self.modal.as_mut() {
                        m.login_api_key = false;
                        m.login_provider = None;
                    }
                }
            }
            PickOutcome::Picked { id, label } => match kind {
                ModalKind::Theme => {
                    let name = crate::theme::current().name.to_string();
                    crate::theme::set_theme(&label);
                    self.modal = None;
                    out.push(TuiIntent::SetTheme(name));
                }
                ModalKind::Model => {
                    if let Some(choice) = self
                        .model_choices
                        .iter()
                        .find(|c| format!("{}::{}", c.provider, c.model) == id)
                        .cloned()
                    {
                        let provider = choice.provider.clone();
                        let model = choice.model.clone();
                        self.modal = None;
                        out.push(TuiIntent::SetModel { provider, model });
                    }
                }
                ModalKind::Thinking => {
                    self.thinking_level = label.clone();
                    self.modal = None;
                    out.push(TuiIntent::SetThinking(label));
                }
                ModalKind::Resume => {
                    self.modal = None;
                    out.push(TuiIntent::ResumeSession { id });
                }
                ModalKind::Login => self.login_step_one(&id, &mut out),
                ModalKind::Settings => self.apply_setting_pick(&id, &mut out),
                ModalKind::SubagentModel => {
                    let chosen = if id == "__none__" { None } else { Some(id) };
                    self.setting_subagent_model = chosen.clone();
                    out.push(TuiIntent::SettingChanged(SettingChange::SubagentModel(
                        chosen,
                    )));
                    self.show_settings_modal(Some("subagent_model"));
                }
                ModalKind::Plan => self.apply_plan_pick(&id, &mut out),
                ModalKind::Palette => self.apply_palette_pick(&id, &mut out),
                ModalKind::Tree => {
                    // Enter switches to the highlighted session branch.
                    self.modal = None;
                    out.push(TuiIntent::ResumeSession { id });
                }
                ModalKind::ScopedModels => {
                    // Enter confirms the whole checked set (empty = all models).
                    let mut refs: Vec<String> = Vec::new();
                    for id in checked_ids {
                        let normalized = self
                            .model_choices
                            .iter()
                            .find(|c| {
                                format!("{}::{}", c.provider, c.model) == id || scoped_ref(c) == id
                            })
                            .map(scoped_ref);
                        if let Some(r) = normalized.or(Some(id)) {
                            if !refs.contains(&r) {
                                refs.push(r);
                            }
                        }
                    }
                    self.scoped_models = refs.clone();
                    self.modal = None;
                    out.push(TuiIntent::SetScopedModels(refs));
                }
                ModalKind::Ask | ModalKind::MarkdownViewer => {}
            },
            PickOutcome::Submitted {
                first,
                second,
                input,
            } => {
                if kind == ModalKind::Login {
                    let provider = if first.is_empty() {
                        modal.login_provider.clone().unwrap_or_default()
                    } else {
                        first
                    };
                    self.login_step_two(&provider, &second, input, &mut out);
                } else if kind == ModalKind::Plan {
                    self.apply_plan_second_step(&first, input.unwrap_or_default(), &mut out);
                }
            }
        }
        out
    }

    /// Login step 1 confirmed: move to the method picker (or the API key
    /// field when the provider has no OAuth).
    fn login_step_one(&mut self, provider_id: &str, out: &mut Vec<TuiIntent>) {
        let provider = self
            .login_choices
            .iter()
            .find(|p| p.provider == provider_id)
            .cloned();
        let Some(provider) = provider else {
            self.modal = None;
            return;
        };
        let supports_oauth = provider.supports_oauth;
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        modal.login_provider = Some(provider.provider.clone());
        if supports_oauth {
            let methods = vec![
                PickerItem::new("oauth", "OAuth (browser)").with_badge("[OAuth]"),
                PickerItem::new("apikey", "Paste API key").with_badge("[API key]"),
            ];
            modal.picker.first_pick = Some(provider.provider.clone());
            modal.picker.second = Some(SecondStep {
                title: format!("Login · {} · method", provider.provider),
                items: methods,
                prompt: String::new(),
                masked: false,
            });
            modal.picker.second_selected = 0;
        } else {
            // No OAuth: go straight to the masked API key field.
            modal.login_api_key = true;
            modal.picker.first_pick = Some(provider.provider.clone());
            modal.picker.second = Some(SecondStep {
                title: format!("Login · {} · API key", provider.provider),
                items: Vec::new(),
                prompt: format!("{} API key (masked):", provider.provider),
                masked: true,
            });
            modal.picker.second_input = InputField::new();
        }
        let _ = out;
    }

    /// Login step 2 confirmed: emit the OAuth or ApiKey intent.
    fn login_step_two(
        &mut self,
        provider: &str,
        method_label: &str,
        input: Option<String>,
        out: &mut Vec<TuiIntent>,
    ) {
        let Some(modal) = self.modal.as_mut() else {
            return;
        };
        let provider = provider.to_string();
        let method = if let Some(key) = input {
            LoginMethod::ApiKey { key }
        } else if method_id(method_label) == "oauth" {
            LoginMethod::OAuth
        } else {
            // "Paste API key" row -> masked field on the same modal.
            modal.login_api_key = true;
            modal.picker.second_input = InputField::new();
            modal.picker.second = Some(SecondStep {
                title: format!("Login · {provider} · API key"),
                items: Vec::new(),
                prompt: format!("{provider} API key (masked):"),
                masked: true,
            });
            return;
        };
        self.modal = None;
        out.push(TuiIntent::Login { provider, method });
    }

    /// Cycle interaction mode (`Ask -> Normal -> Auto -> Ask`), persist via
    /// `SettingChanged`, and flash a concise footer toast.
    pub fn cycle_mode(&mut self, out: &mut Vec<TuiIntent>) {
        let next = self.options.mode.cycle();
        self.set_mode(next);
        self.toast = Some(crate::hyperlinks::Toast::new(format!(
            "mode: {}",
            next.label().to_ascii_uppercase()
        )));
        out.push(TuiIntent::SettingChanged(SettingChange::Mode(
            next.label().to_string(),
        )));
    }

    /// Cycle through the active model's supported reasoning levels, persist via
    /// `SettingChanged`, and flash a concise footer toast.
    pub fn cycle_thinking_level(&mut self, out: &mut Vec<TuiIntent>) {
        if self.thinking_levels.is_empty() {
            return;
        }
        if self.thinking_levels.len() == 1 {
            let only = self.thinking_levels[0].clone();
            self.set_thinking_level(&only);
            self.toast = Some(crate::hyperlinks::Toast::new(format!(
                "reasoning: {} (only mode)",
                only.to_ascii_uppercase()
            )));
            return;
        }
        let idx = self
            .thinking_levels
            .iter()
            .position(|l| l == &self.thinking_level)
            .unwrap_or(0);
        let next = self.thinking_levels[(idx + 1) % self.thinking_levels.len()].clone();
        self.set_thinking_level(&next);
        self.toast = Some(crate::hyperlinks::Toast::new(format!(
            "reasoning: {}",
            next.to_ascii_uppercase()
        )));
        out.push(TuiIntent::SettingChanged(SettingChange::Thinking(next)));
    }

    // ------------------------------------------------------------------
    // Scrolling
    // ------------------------------------------------------------------

    /// True while smooth trackpad scrolling is gliding toward `scroll_target`.
    pub fn is_scroll_animating(&self) -> bool {
        (self.scroll_target - self.scroll_pos).abs() >= 0.05
    }

    /// Advance smooth scroll interpolation by `dt_secs`. Returns `true` when
    /// the integer visible row `self.scroll` changed (zero wasted redraws).
    pub fn step_scroll(&mut self, dt_secs: f64) -> bool {
        self.commit_scroll_pin();
        if !self.is_scroll_animating() {
            return false;
        }
        if crate::draw::last_transcript_area().is_some() {
            let max_scroll = crate::draw::last_transcript_max_scroll() as f64;
            self.scroll_target = self.scroll_target.clamp(0.0, max_scroll);
        }
        let diff = self.scroll_target - self.scroll_pos;
        let prev = self.scroll;
        if diff.abs() < 0.35 {
            self.scroll_pos = self.scroll_target;
        } else {
            let alpha = 1.0 - (-dt_secs.clamp(0.004, 0.05) * 20.0).exp();
            self.scroll_pos += diff * alpha;
        }
        self.scroll = self.scroll_pos.round().max(0.0) as usize;
        if self.scroll == 0 && self.scroll_target < 0.5 {
            self.unread_lines = 0;
            self.follow = true;
        } else if self.scroll > 0 {
            self.follow = false;
        }
        self.scroll != prev
    }

    /// Queue a velocity-aware smooth scroll impulse (`+` up toward older, `-` down toward tail).
    fn queue_wheel_scroll(&mut self, dir: f64, has_area: bool, max_scroll: usize) -> bool {
        let now = std::time::Instant::now();
        let impulse = match self.last_wheel_at {
            Some(prev_t) => {
                let dt_ms = now.duration_since(prev_t).as_millis();
                if dt_ms < 16 {
                    5.5
                } else if dt_ms < 30 {
                    3.5
                } else if dt_ms < 55 {
                    2.0
                } else {
                    1.0
                }
            }
            None => 1.0,
        };
        self.last_wheel_at = Some(now);
        // Keep scroll_pos synced if scroll was mutated directly (e.g. clear/drag).
        if (self.scroll_pos.round() as usize) != self.scroll && !self.is_scroll_animating() {
            self.scroll_pos = self.scroll as f64;
            self.scroll_target = self.scroll as f64;
        }
        // If reversing direction mid-glide, snap target to current position for instant reversal.
        let current_dir = (self.scroll_target - self.scroll_pos).signum();
        if current_dir != 0.0 && current_dir != dir.signum() && self.is_scroll_animating() {
            self.scroll_target = self.scroll_pos;
        }
        let mut next_target = (self.scroll_target + dir * impulse).max(0.0);
        if has_area {
            next_target = next_target.min(max_scroll as f64);
        }
        let target_changed = (next_target - self.scroll_target).abs() >= 1e-3;
        self.scroll_target = next_target;
        let prev = self.scroll;
        // Immediate 1-line nudge on the first tick so slow scrolling has 0 ms latency.
        let diff = self.scroll_target - self.scroll_pos;
        if diff.abs() >= 0.5 && (self.scroll_pos.round() as usize) == prev {
            self.scroll_pos += diff.signum() * diff.abs().min(1.0);
            self.scroll = self.scroll_pos.round().max(0.0) as usize;
        }
        if self.scroll == 0 && self.scroll_target < 0.5 {
            self.unread_lines = 0;
            self.follow = true;
        } else if self.scroll > 0 || self.scroll_target > 0.0 {
            self.follow = false;
        }
        self.scroll != prev || (target_changed && self.is_scroll_animating())
    }

    /// Smoothly glide the transcript up by `lines`.
    pub fn scroll_up_smooth(&mut self, lines: usize) {
        self.commit_scroll_pin();
        if lines == 0 {
            return;
        }
        let max_scroll = crate::draw::last_transcript_max_scroll() as f64;
        let has_area = crate::draw::last_transcript_area().is_some();
        let mut target = self.scroll_target + lines as f64;
        if has_area {
            target = target.min(max_scroll);
        }
        self.scroll_target = target;
        self.follow = false;
        if self.scroll_pos < self.scroll_target {
            self.scroll_pos = (self.scroll_pos + 1.0).min(self.scroll_target);
            self.scroll = self.scroll_pos.round().max(0.0) as usize;
        }
    }

    /// Smoothly glide the transcript down by `lines`.
    pub fn scroll_down_smooth(&mut self, lines: usize) {
        self.commit_scroll_pin();
        if lines == 0 {
            return;
        }
        self.scroll_target = (self.scroll_target - lines as f64).max(0.0);
        if self.scroll_pos > self.scroll_target {
            self.scroll_pos = (self.scroll_pos - 1.0).max(self.scroll_target);
            self.scroll = self.scroll_pos.round().max(0.0) as usize;
        }
        if self.scroll == 0 && self.scroll_target < 0.5 {
            self.unread_lines = 0;
            self.follow = true;
        }
    }

    /// Scroll the transcript up (towards older output) by `lines`.
    pub fn scroll_up(&mut self, lines: usize) {
        if lines == 0 {
            return;
        }
        self.scroll = self.scroll.saturating_add(lines);
        self.scroll_pos = self.scroll as f64;
        self.scroll_target = self.scroll as f64;
        self.follow = false;
    }

    /// Scroll the transcript down (towards the tail) by `lines`. Resumes
    /// auto-follow once the tail is reached.
    pub fn scroll_down(&mut self, lines: usize) {
        if lines == 0 {
            return;
        }
        self.scroll = self.scroll.saturating_sub(lines);
        self.scroll_pos = self.scroll as f64;
        self.scroll_target = self.scroll as f64;
        if self.scroll == 0 {
            self.unread_lines = 0;
            self.follow = true;
        }
    }

    fn scroll_to_tail(&mut self) {
        self.scroll = 0;
        self.scroll_pos = 0.0;
        self.scroll_target = 0.0;
        self.prev_total_lines.set(0);
        self.pending_scroll_pin.set(0);
        self.follow = true;
    }

    // ------------------------------------------------------------------
    // Key handling
    // ------------------------------------------------------------------

    /// Handle one key press, returning the intents the runtime must execute.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<TuiIntent> {
        // An open modal owns the keyboard until it closes.
        if self.modal.is_some() {
            return self.handle_modal_key(key);
        }
        // Active `Ctrl+F` in-transcript search owns the keyboard until Esc.
        if self.transcript_search.is_some() {
            return self.handle_search_key(key);
        }
        let mut out = Vec::new();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        // Native macOS Cmd (SUPER) chords (Ghostty / iTerm2 / Kitty / Warp).
        if super_key {
            match key.code {
                KeyCode::Char('c') | KeyCode::Char('C') => {
                    // Cmd+C copies the active editor selection; without one it
                    // is a no-op (and never clears the composer or interrupts
                    // the running turn, unlike plain Ctrl+C).
                    self.copy_selection();
                    return out;
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    self.select_all();
                    return out;
                }
                KeyCode::Char('z') if !shift => {
                    self.undo();
                    return out;
                }
                KeyCode::Char('z') | KeyCode::Char('Z') if shift => {
                    self.redo();
                    return out;
                }
                KeyCode::Left => {
                    let line_start = self.input[..self.cursor]
                        .rfind('\n')
                        .map(|i| i + 1)
                        .unwrap_or(0);
                    self.move_cursor_to(line_start, shift);
                    return out;
                }
                KeyCode::Right => {
                    let line_end = self.input[self.cursor..]
                        .find('\n')
                        .map(|i| self.cursor + i)
                        .unwrap_or(self.input.len());
                    self.move_cursor_to(line_end, shift);
                    return out;
                }
                KeyCode::Backspace => {
                    self.delete_to_line_start();
                    return out;
                }
                _ => {}
            }
        }

        // Global Ctrl chords.
        if ctrl {
            match key.code {
                // Ctrl+Shift+C copies the active selection. Checked before the
                // plain Ctrl+C (clear / interrupt) branch so shift never
                // inserts a `C` or wipes the composer.
                KeyCode::Char('c') | KeyCode::Char('C') if shift => {
                    self.copy_selection();
                    return out;
                }
                KeyCode::Char('c') => {
                    if self.working {
                        out.push(TuiIntent::Interrupt);
                    } else if !self.input.is_empty() {
                        self.push_undo();
                        self.input.clear();
                        self.cursor = 0;
                        self.selection_anchor = None;
                        self.popup = None;
                        self.history_nav = None;
                    } else {
                        out.push(TuiIntent::Quit);
                    }
                    return out;
                }
                KeyCode::Char('d') => {
                    if self.input.is_empty() {
                        out.push(TuiIntent::Quit);
                    }
                    return out;
                }
                KeyCode::Char('b') => {
                    self.toggle_hud();
                    return out;
                }
                KeyCode::Char('l') => {
                    self.scroll_to_tail();
                    return out;
                }
                KeyCode::Char('f') => {
                    self.open_transcript_search();
                    return out;
                }
                KeyCode::Char('g') => {
                    out.push(TuiIntent::OpenExternalEditor);
                    return out;
                }
                KeyCode::Char('p') => {
                    self.open_command_palette();
                    return out;
                }
                KeyCode::Char('v') => {
                    self.attach_clipboard_image();
                    return out;
                }
                KeyCode::Char('t') => {
                    self.toggle_thinking_expanded();
                    return out;
                }
                KeyCode::Char('o') => {
                    self.toggle_tools_expanded();
                    return out;
                }
                KeyCode::Char('u') => {
                    self.delete_to_line_start();
                    return out;
                }
                KeyCode::Char('w') => {
                    self.delete_word_backward();
                    return out;
                }
                KeyCode::Char('a') | KeyCode::Char('A') => {
                    if shift {
                        self.select_all();
                    } else {
                        self.move_cursor_to(0, false);
                    }
                    return out;
                }
                KeyCode::Char('e') | KeyCode::Char('E') => {
                    self.move_cursor_to(self.input.len(), shift);
                    return out;
                }
                KeyCode::Char('z') if !shift => {
                    self.undo();
                    return out;
                }
                KeyCode::Char('z') | KeyCode::Char('Z') if shift => {
                    self.redo();
                    return out;
                }
                KeyCode::Char('k') => {
                    if self.input.is_empty() {
                        self.open_command_palette();
                    } else {
                        self.kill_to_line_end();
                    }
                    return out;
                }
                KeyCode::Char('y') => {
                    if self.input.is_empty() && self.kill_ring.is_empty() {
                        self.copy_last_assistant_response();
                    } else {
                        self.yank();
                    }
                    return out;
                }
                KeyCode::Char('m') | KeyCode::Char('M') => {
                    self.cycle_mode(&mut out);
                    return out;
                }
                KeyCode::Char('r') | KeyCode::Char('R') => {
                    self.cycle_thinking_level(&mut out);
                    return out;
                }
                KeyCode::Char('j') | KeyCode::Char('n') => {
                    self.insert_newline();
                    return out;
                }
                KeyCode::Left => {
                    let target = prev_word_boundary(&self.input, self.cursor);
                    self.move_cursor_to(target, shift);
                    return out;
                }
                KeyCode::Right => {
                    let target = next_word_boundary(&self.input, self.cursor);
                    self.move_cursor_to(target, shift);
                    return out;
                }
                _ => {}
            }
        }

        // Alt / Option word chords (universal macOS & Linux terminal editing).
        if alt {
            match key.code {
                KeyCode::Enter => {
                    self.insert_newline();
                    return out;
                }
                KeyCode::Left | KeyCode::Char('b') | KeyCode::Char('B') => {
                    let target = prev_word_boundary(&self.input, self.cursor);
                    self.move_cursor_to(target, shift);
                    return out;
                }
                KeyCode::Right | KeyCode::Char('f') | KeyCode::Char('F') => {
                    let target = next_word_boundary(&self.input, self.cursor);
                    self.move_cursor_to(target, shift);
                    return out;
                }
                KeyCode::Backspace => {
                    self.delete_word_backward();
                    return out;
                }
                KeyCode::Delete | KeyCode::Char('d') | KeyCode::Char('D') => {
                    self.delete_word_forward();
                    return out;
                }
                _ => {}
            }
        }

        match key.code {
            // Shift+Enter inserts a newline instead of submitting.
            KeyCode::Enter if shift => self.insert_newline(),
            // Ctrl+Enter while working instantly steers the active turn.
            KeyCode::Enter
                if ctrl
                    && self.working
                    && self.popup.is_none()
                    && !self.input.trim().is_empty()
                    && !self.input.trim_start().starts_with('/') =>
            {
                return self.submit_steer(&mut out);
            }
            // Plain Enter submits; when the autocomplete popup is open, Enter
            // submits immediately if the typed command is already an exact match.
            KeyCode::Enter => {
                if self.popup.is_some() {
                    let exact = self
                        .popup
                        .as_ref()
                        .and_then(|p| p.candidates.get(p.selected))
                        .map(|c| format!("/{}", c.name));
                    if exact.as_deref() == Some(self.input.trim()) {
                        return self.submit(&mut out);
                    }
                    self.accept_autocomplete();
                    return out;
                }
                return self.submit(&mut out);
            }
            KeyCode::Char(c) if !ctrl => {
                self.insert_char(c);
            }
            KeyCode::Backspace => self.backspace(),
            KeyCode::Delete => self.delete_forward(),
            KeyCode::Left => {
                if !shift {
                    if let Some((start, _)) = self.selection_range() {
                        self.move_cursor_to(start, false);
                        return out;
                    }
                }
                let target = prev_boundary(&self.input, self.cursor);
                self.move_cursor_to(target, shift);
            }
            KeyCode::Right => {
                if !shift {
                    if let Some((_, end)) = self.selection_range() {
                        self.move_cursor_to(end, false);
                        return out;
                    }
                }
                let target = next_boundary(&self.input, self.cursor);
                self.move_cursor_to(target, shift);
            }
            KeyCode::Up => {
                if self.popup.is_some() {
                    self.move_popup(-1);
                } else if self.input.is_empty() && !self.queued_prompts.is_empty() {
                    if let Some(prompt) = self.queued_prompts.pop_back() {
                        self.set_input(&prompt);
                        self.set_toast("editing queued follow-up");
                        out.push(TuiIntent::PopFollowUp);
                    }
                } else if self.input.contains('\n') && self.history_nav.is_none() {
                    self.selection_anchor = None;
                    self.move_cursor(-1);
                } else {
                    self.selection_anchor = None;
                    self.history_prev();
                }
            }
            KeyCode::Down => {
                if self.popup.is_some() {
                    self.move_popup(1);
                } else if self.input.contains('\n') && self.history_nav.is_none() {
                    self.selection_anchor = None;
                    self.move_cursor(1);
                } else {
                    self.selection_anchor = None;
                    self.history_next();
                }
            }
            KeyCode::Home => {
                self.move_cursor_to(0, shift);
            }
            KeyCode::End => {
                self.move_cursor_to(self.input.len(), shift);
            }
            KeyCode::Tab => {
                if self.popup.is_some() {
                    self.accept_autocomplete();
                } else if self.working
                    && !self.input.trim().is_empty()
                    && !self.input.trim_start().starts_with('/')
                {
                    return self.submit_steer(&mut out);
                } else if self.input.is_empty() {
                    self.insert_char('/');
                }
            }
            KeyCode::BackTab => {
                if self.popup.is_some() {
                    self.move_popup(-1);
                } else {
                    self.cycle_mode(&mut out);
                }
            }
            KeyCode::Esc => {
                if self.popup.is_some() {
                    self.close_popup();
                } else if self.active_tool.as_deref() == Some("__demo__") {
                    self.working = false;
                    self.active_tool = None;
                } else if self.working {
                    out.push(TuiIntent::Interrupt);
                } else if self.input.starts_with('/') {
                    self.close_popup();
                }
            }
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll_down(10),
            _ => {}
        }
        out
    }

    /// Submit the composer contents, emitting intents.
    fn submit(&mut self, out: &mut Vec<TuiIntent>) -> Vec<TuiIntent> {
        let raw = self.input.trim().to_string();
        if raw.is_empty() {
            return std::mem::take(out);
        }
        self.remember(&raw);
        self.input.clear();
        self.cursor = 0;
        self.selection_anchor = None;
        self.popup = None;
        self.history_nav = None;
        self.history_stash.clear();
        self.follow = true;

        if let Some(rest) = raw
            .strip_prefix('/')
            .filter(|r| !r.split_whitespace().next().unwrap_or("").contains('/'))
        {
            let mut parts = rest.splitn(2, char::is_whitespace);
            let name = parts.next().unwrap_or("").trim().to_ascii_lowercase();
            let args = parts.next().unwrap_or("").trim().to_string();
            match name.as_str() {
                "help" => {
                    for line in help_lines() {
                        self.push_block(BlockStyle::Notice, line, None, false);
                    }
                    return std::mem::take(out);
                }
                "hud" => {
                    self.apply_hud_command(&args);
                    return std::mem::take(out);
                }
                "theme" => {
                    self.apply_theme_command(&args, out);
                    return std::mem::take(out);
                }
                "model" => {
                    if args.is_empty() {
                        self.open_model_picker();
                        return std::mem::take(out);
                    }
                    out.push(TuiIntent::Slash { name, args });
                    return std::mem::take(out);
                }
                "thinking" | "think" | "reasoning" => {
                    if args.is_empty() {
                        self.open_thinking_picker();
                        return std::mem::take(out);
                    }
                    out.push(TuiIntent::SetThinking(args.trim().to_ascii_lowercase()));
                    return std::mem::take(out);
                }
                "view" => {
                    if !args.trim().is_empty() {
                        // `/view <file.md>` opens the full-screen markdown viewer
                        // (handled by CLI which resolves/reads the file).
                        out.push(TuiIntent::Slash { name, args });
                        return std::mem::take(out);
                    }
                    // No argument: toggle compact/expanded transcript view.
                    let expanded = self.toggle_view_expanded();
                    self.push_notice(if expanded {
                        "view: expanded"
                    } else {
                        "view: compact"
                    });
                    return std::mem::take(out);
                }
                "trace" => {
                    // TUI-local: mirror every agent event as a compact
                    // `[trace] ...` notice row.
                    let enabled = self.toggle_trace_enabled();
                    self.push_notice(if enabled { "trace: on" } else { "trace: off" });
                    return std::mem::take(out);
                }
                "auto" => {
                    // The CLI persists and applies `Auto` mode for the shared
                    // `/mode` handler.
                    out.push(TuiIntent::Slash {
                        name: "mode".to_string(),
                        args: "auto".to_string(),
                    });
                    return std::mem::take(out);
                }
                "resume" => {
                    if args.is_empty() {
                        self.open_resume_picker();
                        return std::mem::take(out);
                    }
                    out.push(TuiIntent::ResumeSession { id: args });
                    return std::mem::take(out);
                }
                "login" => {
                    if args.is_empty() {
                        self.open_login_picker();
                        return std::mem::take(out);
                    }
                    out.push(TuiIntent::Slash { name, args });
                    return std::mem::take(out);
                }
                "settings" => {
                    self.open_settings_picker();
                    return std::mem::take(out);
                }
                "tree" => {
                    // Any arguments are ignored: the modal is the surface.
                    self.open_tree_picker();
                    return std::mem::take(out);
                }
                "scoped-models" | "scopedmodels" | "scoped" => {
                    self.open_scoped_models_picker();
                    return std::mem::take(out);
                }
                "anim" => {
                    self.working = !self.working;
                    self.active_tool = if self.working {
                        Some("__demo__".to_string())
                    } else {
                        None
                    };
                    if self.working {
                        self.push_notice("kinetic animation preview running (cycles Coding · Terminal · Scanning · Reasoning · Swarm) · press Esc to stop");
                    } else {
                        self.push_notice("kinetic animation preview stopped");
                    }
                    return std::mem::take(out);
                }
                "steer" => {
                    let body = args.trim().to_string();
                    if body.is_empty() {
                        self.push_notice("usage: /steer <prompt> (or press Tab while working)");
                    } else if self.working {
                        self.push_notice(&format!(
                            "⚡ steering next step: {}",
                            truncate_preview(&body, 72)
                        ));
                        out.push(TuiIntent::Steer(body));
                    } else {
                        self.push_block(BlockStyle::User, &body, None, false);
                        out.push(TuiIntent::Submit(body));
                    }
                    return std::mem::take(out);
                }
                "followup" | "follow-up" | "queue" => {
                    let body = args.trim().to_string();
                    if body.is_empty() {
                        if self.queued_prompts.is_empty() {
                            self.push_notice(
                                "usage: /followup <prompt> (or press Enter while working)",
                            );
                        } else {
                            self.push_notice(&format!(
                                "{} follow-up(s) queued · press ↑ on empty input to edit or /queue clear",
                                self.queued_prompts.len()
                            ));
                        }
                    } else if body.eq_ignore_ascii_case("clear") {
                        self.queued_prompts.clear();
                        self.set_toast("cleared queued follow-ups");
                        out.push(TuiIntent::ClearFollowUps);
                    } else if self.working {
                        self.queued_prompts.push_back(body.clone());
                        self.push_notice(&format!(
                            "↳ queued follow-up (#{}): {} · ↑ edit · Tab steer",
                            self.queued_prompts.len(),
                            truncate_preview(&body, 72)
                        ));
                        out.push(TuiIntent::FollowUp(body));
                    } else {
                        self.push_block(BlockStyle::User, &body, None, false);
                        out.push(TuiIntent::Submit(body));
                    }
                    return std::mem::take(out);
                }
                "quit" | "exit" | "q" => {
                    out.push(TuiIntent::Quit);
                    return std::mem::take(out);
                }
                "clear" => {
                    // The runtime can still handle the intent, but the cockpit
                    // clears immediately so the screen matches the command.
                    self.clear_transcript();
                    out.push(TuiIntent::Clear);
                    return std::mem::take(out);
                }
                "" => {
                    self.push_notice("empty command: type /help for the command list");
                    return std::mem::take(out);
                }
                _ => {
                    out.push(TuiIntent::Slash { name, args });
                    return std::mem::take(out);
                }
            }
        }

        if self.working {
            self.queued_prompts.push_back(raw.clone());
            self.push_notice(&format!(
                "↳ queued follow-up (#{}): {} · ↑ edit · Tab steer",
                self.queued_prompts.len(),
                truncate_preview(&raw, 72)
            ));
            out.push(TuiIntent::FollowUp(raw));
            return std::mem::take(out);
        }

        self.push_block(BlockStyle::User, &raw, None, false);
        out.push(TuiIntent::Submit(raw));
        std::mem::take(out)
    }

    fn submit_steer(&mut self, out: &mut Vec<TuiIntent>) -> Vec<TuiIntent> {
        let raw = self.input.trim().to_string();
        if raw.is_empty() {
            return std::mem::take(out);
        }
        self.remember(&raw);
        self.input.clear();
        self.cursor = 0;
        self.selection_anchor = None;
        self.popup = None;
        self.history_nav = None;
        self.history_stash.clear();
        self.follow = true;
        self.push_notice(&format!(
            "⚡ steering next step: {}",
            truncate_preview(&raw, 72)
        ));
        out.push(TuiIntent::Steer(raw));
        std::mem::take(out)
    }

    fn apply_theme_command(&mut self, args: &str, out: &mut Vec<TuiIntent>) {
        if args.is_empty() {
            self.open_theme_picker();
            return;
        }
        if crate::theme::set_theme(args) {
            let active = crate::theme::current().name.to_string();
            self.push_notice(&format!("theme switched to: {active}"));
            out.push(TuiIntent::SetTheme(active));
        } else {
            let names = crate::theme::theme_names().join(", ");
            self.push_notice(&format!("unknown theme '{args}' · available: {names}"));
        }
    }

    fn apply_hud_command(&mut self, args: &str) {
        if args.is_empty() {
            self.push_notice(&format!(
                "hud mode: {} (usage: /hud [cockpit|compact|minimal])",
                self.hud_mode.label()
            ));
            return;
        }
        match HudMode::parse(args) {
            Some(mode) => {
                self.set_hud_mode(mode);
                self.push_notice(&format!("hud mode: {}", mode.label()));
            }
            None => self.push_notice(&format!(
                "unknown hud mode '{args}' (usage: /hud [cockpit|compact|minimal])"
            )),
        }
    }

    /// Ctrl+B: cockpit <-> compact, restoring the configured mode on the
    /// second press.
    fn toggle_hud(&mut self) {
        if self.hud_toggled {
            self.hud_mode = self.options.hud_mode;
            self.hud_toggled = false;
        } else {
            self.hud_mode = match self.hud_mode {
                HudMode::Cockpit => HudMode::Compact,
                HudMode::Compact | HudMode::Minimal => HudMode::Cockpit,
            };
            self.hud_toggled = true;
        }
    }

    fn remember(&mut self, text: &str) {
        if self.history.last().map(|h| h.as_str()) == Some(text) {
            return;
        }
        self.history.push(text.to_string());
        if self.history.len() > MAX_HISTORY {
            let overflow = self.history.len() - MAX_HISTORY;
            self.history.drain(0..overflow);
        }
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.history_nav {
            None => {
                self.history_stash = self.input.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_nav = Some(idx);
        self.input = self.history[idx].clone();
        self.cursor = self.input.len();
        self.popup = None;
    }

    fn history_next(&mut self) {
        let Some(idx) = self.history_nav else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_nav = None;
            self.input = std::mem::take(&mut self.history_stash);
        } else {
            self.history_nav = Some(idx + 1);
            self.input = self.history[idx + 1].clone();
        }
        self.cursor = self.input.len();
        self.popup = None;
    }

    // ------------------------------------------------------------------
    // Mouse
    // ------------------------------------------------------------------

    /// Handle a mouse event (transcript wheel + drag selection + gutter scrollbar +
    /// click-to-place cursor in the composer).
    pub fn handle_mouse(&mut self, event: MouseEvent) -> bool {
        if let Some(modal) = self.modal.as_mut() {
            if modal.kind == ModalKind::MarkdownViewer {
                let (vh, tl) = VIEWER_METRICS.with(std::cell::Cell::get);
                if let Some(viewer) = modal.viewer.as_mut() {
                    if vh > 0 {
                        viewer.viewport_height = vh;
                        viewer.total_lines = tl;
                    }
                    match event.kind {
                        MouseEventKind::ScrollUp => {
                            let prev = viewer.scroll;
                            viewer.scroll_up(3);
                            return viewer.scroll != prev;
                        }
                        MouseEventKind::ScrollDown => {
                            let prev = viewer.scroll;
                            viewer.scroll_down(3);
                            return viewer.scroll != prev;
                        }
                        _ => return false,
                    }
                }
            }
            // Swallow mouse events while any modal is open so clicks/scrolls
            // never bleed through to the transcript or composer underneath.
            return false;
        }
        use crate::selection;
        let area = crate::draw::last_transcript_area();
        let max_scroll = crate::draw::last_transcript_max_scroll();
        match event.kind {
            MouseEventKind::ScrollUp => {
                self.queue_wheel_scroll(1.0, area.is_some(), max_scroll)
            }
            MouseEventKind::ScrollDown => {
                self.queue_wheel_scroll(-1.0, area.is_some(), max_scroll)
            }
            MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                if let Some(area) = area {
                    let in_transcript = event.column >= area.x
                        && event.column < area.right()
                        && event.row >= area.y
                        && event.row < area.bottom();
                    if in_transcript {
                        // Floating unread pill jumps back to the tail (only when actually visible).
                        if self.scroll > 0
                            && self.transcript_search.is_none()
                            && self.queued_prompts.is_empty()
                        {
                            if let Some(pill) =
                                crate::draw::unread_pill_rect(area, self.unread_lines)
                            {
                                if event.column >= pill.x
                                    && event.column < pill.right()
                                    && event.row >= pill.y
                                    && event.row < pill.bottom()
                                {
                                    self.scroll_to_tail();
                                    return true;
                                }
                            }
                        }
                        // Gutter scrollbar: click/drag scrubs proportionally.
                        if selection::is_scrollbar_col(area, event.column, max_scroll) {
                            self.scrollbar_dragging = true;
                            let off = selection::scrollbar_offset(area, event.row, max_scroll);
                            self.scroll = off;
                            self.scroll_pos = off as f64;
                            self.scroll_target = off as f64;
                            self.follow = off == 0;
                            if off == 0 {
                                self.unread_lines = 0;
                            }
                            return true;
                        }
                        // Multi-click detection: 2 = word, 3 = line.
                        let now = std::time::Instant::now();
                        let click_count = match self.last_click {
                            Some((t, c, r, n))
                                if c == event.column
                                    && r == event.row
                                    && now.duration_since(t)
                                        < std::time::Duration::from_millis(400) =>
                            {
                                if n >= 3 {
                                    1
                                } else {
                                    n + 1
                                }
                            }
                            _ => 1,
                        };
                        self.last_click = Some((now, event.column, event.row, click_count));
                        if click_count == 2 || click_count == 3 {
                            let lines = crate::draw::last_transcript_lines();
                            let sel = if click_count == 2 {
                                selection::word_selection_at(&lines, area, event.column, event.row)
                            } else {
                                selection::line_selection_at(&lines, area, event.column, event.row)
                            };
                            if let Some(sel) = sel {
                                let text = sel.extract_text(&lines, area);
                                self.transcript_selection = sel;
                                if !text.is_empty() {
                                    self.copy_text_to_clipboard(&text);
                                }
                                return true;
                            }
                        }
                        self.transcript_selection.start(event.column, event.row);
                        return true;
                    }
                }
                // Editor click-to-place cursor (existing behaviour).
                if let Some((ex, ey, ew, eh)) = self.editor_inner_rect.get() {
                    if event.column >= ex
                        && event.column < ex + ew
                        && event.row >= ey
                        && event.row < ey + eh
                        && !self.input.is_empty()
                    {
                        let rel_col = (event.column - ex) as usize;
                        let target = index_for_col(&self.input, rel_col);
                        self.move_cursor_to(target, false);
                        return true;
                    }
                }
                false
            }
            MouseEventKind::Drag(crossterm::event::MouseButton::Left) => {
                if self.scrollbar_dragging {
                    if let Some(area) = area {
                        let off = selection::scrollbar_offset(area, event.row, max_scroll);
                        self.scroll = off;
                        self.scroll_pos = off as f64;
                        self.scroll_target = off as f64;
                        self.follow = off == 0;
                        if off == 0 {
                            self.unread_lines = 0;
                        }
                        return true;
                    }
                }
                if self.transcript_selection.dragging {
                    self.transcript_selection.extend(event.column, event.row);
                    return true;
                }
                false
            }
            MouseEventKind::Up(crossterm::event::MouseButton::Left) => {
                if self.scrollbar_dragging {
                    self.scrollbar_dragging = false;
                    return true;
                }
                if self.transcript_selection.dragging {
                    self.transcript_selection.finish();
                    if self.transcript_selection.is_empty() {
                        self.transcript_selection.clear();
                        // Single click (no drag): check for code-block copy header
                        // or individual tool/thinking card expand/collapse.
                        if let Some(area) = area {
                            if event.row >= area.y && event.row < area.bottom() {
                                let rel_row = (event.row - area.y) as usize;
                                let lines = crate::draw::last_transcript_lines();
                                let clicked_text = lines
                                    .get(rel_row)
                                    .map(|l| l.text.trim())
                                    .unwrap_or("");
                                if let Some(idx) = crate::draw::transcript_block_at_row(event.row) {
                                    if let Some(block) = self.blocks.get(idx) {
                                        if block.style == BlockStyle::Assistant
                                            && clicked_text.starts_with("┃ ")
                                            && clicked_text.ends_with("copy")
                                        {
                                            if let Some(code) = extract_fenced_code_near(&block.text, clicked_text) {
                                                let n_lines = code.lines().count().max(1);
                                                self.copy_text_to_clipboard(&code);
                                                self.set_toast(format!("copied {n_lines} lines"));
                                                return true;
                                            }
                                        }
                                        if matches!(
                                            block.style,
                                            BlockStyle::Tool
                                                | BlockStyle::ToolError
                                                | BlockStyle::Thinking
                                        ) && !block.live
                                        {
                                            self.toggle_block_expanded(idx);
                                            return true;
                                        }
                                    }
                                }
                            }
                        }
                        return true;
                    }
                    let lines = crate::draw::last_transcript_lines();
                    if let Some(area) = area {
                        let text = self.transcript_selection.extract_text(&lines, area);
                        if !text.is_empty() {
                            self.copy_text_to_clipboard(&text);
                        } else {
                            self.transcript_selection.clear();
                        }
                    }
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    // ------------------------------------------------------------------
    // Agent events
    // ------------------------------------------------------------------

    /// Consume one runtime event and update the visible state.
    pub fn handle_agent_event(&mut self, event: AgentEvent) {
        if self.trace_enabled {
            if let Some(line) = trace_line(&event) {
                // Bounded by the same MAX_BLOCKS cap as every other block, so a
                // long live trace can never grow the transcript without limit.
                self.push_block(BlockStyle::Notice, line, None, false);
            }
        }
        match event {
            AgentEvent::TurnStarted { .. } => {
                self.turn_started = Some(Instant::now());
                self.elapsed_secs = 0;
                self.working = true;
                self.stream_active = false;
                self.pending_tools.clear();
                self.follow = true;
            }
            AgentEvent::Stream(ev) => match ev {
                StreamEvent::TextDelta { delta } => {
                    self.stream_active = true;
                    if delta.is_empty() {
                        return;
                    }
                    self.finalize_live_thinking();
                    let active = self.working || self.stream_active;
                    let clean = sanitize(&delta);
                    if let Some(pos) = self.find_current_step_block(BlockStyle::Assistant, active) {
                        self.blocks[pos].text.push_str(&clean);
                        if self.blocks[pos].text.len() > MAX_STREAM_BYTES {
                            let trim_at = self.blocks[pos].text.len() - MAX_STREAM_BYTES;
                            let cut = self.blocks[pos].text.ceil_char_boundary(trim_at);
                            self.blocks[pos].text.drain(..cut);
                        }
                        self.blocks[pos].live = true;
                        if !self.follow {
                            self.unread_lines = self.unread_lines.saturating_add(1);
                        }
                    } else {
                        self.append_stream(&delta);
                    }
                }
                StreamEvent::ThinkingDelta { delta } => {
                    self.stream_active = true;
                    if !delta.is_empty() {
                        let active = self.working || self.stream_active;
                        let clean = sanitize(&delta);
                        if let Some(pos) = self.find_current_step_block(BlockStyle::Thinking, active) {
                            self.blocks[pos].text.push_str(&clean);
                            if self.blocks[pos].text.len() > MAX_STREAM_BYTES {
                                let trim_at = self.blocks[pos].text.len() - MAX_STREAM_BYTES;
                                let cut = self.blocks[pos].text.ceil_char_boundary(trim_at);
                                self.blocks[pos].text.drain(..cut);
                            }
                            self.blocks[pos].live = true;
                        } else if let Some(ast_pos) =
                            self.find_current_step_block(BlockStyle::Assistant, active)
                        {
                            // Keep thinking above the assistant reply even when a
                            // provider interleaves `reasoning_content` after `content`.
                            self.blocks.insert(
                                ast_pos,
                                Block {
                                    style: BlockStyle::Thinking,
                                    text: clean,
                                    title: None,
                                    call_id: None,
                                    live: true,
                                },
                            );
                        } else {
                            self.push_block(BlockStyle::Thinking, clean, None, true);
                        }
                    }
                }
                StreamEvent::ToolCallStart { id, name } => {
                    self.stream_active = false;
                    self.finalize_live_thinking();
                    self.active_tool = Some(name.clone());
                    self.pending_tools.push(PendingTool { call_id: id.clone() });
                    let idx =
                        self.push_block(BlockStyle::Tool, "running…".to_string(), Some(name), true);
                    self.blocks[idx].call_id = Some(id);
                }
                StreamEvent::ToolCallDelta { .. } => {}
                StreamEvent::ToolCallEnd {
                    id,
                    name,
                    arguments,
                } => {
                    let preview = format_tool_arg_value(&name, &arguments);
                    if let Some(pos) = self.find_tool_block(&id, &name) {
                        if !preview.is_empty() {
                            self.blocks[pos].text = preview;
                        }
                    }
                    self.pending_tools.retain(|p| p.call_id != id);
                }
                StreamEvent::Usage {
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                } => {
                    let req_usage = Usage {
                        input_tokens,
                        output_tokens,
                        cache_read_tokens,
                        cache_write_tokens,
                    };
                    // Match OpenCode's active context footprint: latest request's
                    // prompt tokens (input + cache_read + cache_write) plus its
                    // output tokens (which become part of the next turn's context).
                    let req_context = req_usage
                        .prompt_tokens()
                        .saturating_add(req_usage.output_tokens);
                    self.usage = req_usage;
                    self.last_request_prompt_tokens = Some(req_context);
                    self.context_tokens = req_context;
                }
                StreamEvent::Done { .. } => {
                    self.stream_active = false;
                    self.finalize_live_thinking();
                }
                StreamEvent::Error { message, .. } => {
                    self.push_block(BlockStyle::Error, message, Some("error".to_string()), false);
                }
            },
            AgentEvent::Message { message } => {
                if self.working && matches!(message.role, Role::User) && !self.queued_prompts.is_empty()
                {
                    let msg_txt = message.text();
                    if self
                        .queued_prompts
                        .front()
                        .is_some_and(|q| q.trim() == msg_txt.trim())
                    {
                        self.queued_prompts.pop_front();
                    }
                }
                self.push_message(message);
            }
            AgentEvent::ToolStarted {
                call_id,
                name,
                arguments_preview,
            } => {
                self.stream_active = false;
                self.finalize_live_thinking();
                self.active_tool = Some(name.clone());
                if !self.pending_tools.iter().any(|p| p.call_id == call_id) {
                    self.pending_tools.push(PendingTool {
                        call_id: call_id.clone(),
                    });
                }
                let clean_arg = format_tool_arg_str(&name, &arguments_preview);
                let text = if clean_arg.is_empty() {
                    "running…".to_string()
                } else {
                    clean_arg
                };
                if let Some(pos) = self.find_tool_block(&call_id, &name) {
                    self.blocks[pos].text = text;
                    self.blocks[pos].call_id = Some(call_id);
                } else {
                    let idx = self.push_block(BlockStyle::Tool, text, Some(name), true);
                    self.blocks[idx].call_id = Some(call_id);
                }
            }
            AgentEvent::ToolFinished {
                call_id,
                name,
                is_error,
                output_preview,
                duration_ms,
            } => {
                self.pending_tools.retain(|p| p.call_id != call_id);
                if self.pending_tools.is_empty() {
                    self.active_tool = None;
                }
                let style = if is_error {
                    BlockStyle::ToolError
                } else {
                    BlockStyle::Tool
                };
                let mut text = output_preview;
                if text.trim().is_empty() {
                    text = if is_error {
                        "failed".to_string()
                    } else {
                        "ok".to_string()
                    };
                }
                if duration_ms > 0 {
                    text.push_str(&format!(" · {}ms", duration_ms));
                }
                if let Some(pos) = self.find_tool_block(&call_id, &name) {
                    let prev_arg = self.blocks[pos].text.clone();
                    self.blocks[pos].style = style;
                    self.blocks[pos].live = false;
                    if !is_error
                        && !crate::diff::looks_like_diff(&text)
                        && !prev_arg.is_empty()
                        && prev_arg != "running…"
                        && !prev_arg.starts_with('{')
                    {
                        let dur = if duration_ms > 0 {
                            format!(" · {}ms", duration_ms)
                        } else {
                            String::new()
                        };
                        self.blocks[pos].text = format!("{prev_arg}{dur}\n{text}");
                    } else {
                        self.blocks[pos].text = text;
                    }
                } else {
                    let idx = self.push_block(style, text, Some(name), false);
                    self.blocks[idx].call_id = Some(call_id);
                }
            }
            AgentEvent::PlanUpdated { plan } => self.set_plan(Some(plan)),
            AgentEvent::SubagentUpdated { run } => self.upsert_subagent(run),
            AgentEvent::SubagentsUpdated { runs } => {
                self.subagents = runs;
                let active = self.subagents.len();
                if active > self.subagent_cap {
                    self.subagent_cap = active;
                }
            }
            AgentEvent::UsageUpdated {
                usage,
                cost_usd,
                model,
            } => {
                self.usage = usage;
                self.context_tokens = self
                    .last_request_prompt_tokens
                    .unwrap_or_else(|| usage.prompt_tokens().saturating_add(usage.output_tokens));
                self.cost_usd = cost_usd;
                if !model.trim().is_empty() {
                    self.options.model_label = model;
                }
            }
            AgentEvent::Compaction {
                summary,
                pruned_entries,
                tokens_before,
                tokens_after,
            } => {
                // Immediately drop the footer context gauge to the post-compaction size.
                self.last_request_prompt_tokens = Some(tokens_after);
                self.context_tokens = tokens_after;
                // Keep routine 1-2 entry micro-compactions silent so they don't
                // clutter the transcript between every turn; show strong or
                // meaningful compactions cleanly.
                let is_trivial_micro =
                    summary.starts_with("micro-compaction") && pruned_entries <= 3;
                if !is_trivial_micro {
                    let detail = format!(
                        "compacted {pruned_entries} entries · {} → {} tokens{}",
                        compact_tokens(tokens_before),
                        compact_tokens(tokens_after),
                        if summary.trim().is_empty() {
                            String::new()
                        } else {
                            format!(" · {}", textwrap::truncate_ellipsis(summary.trim(), 60).0)
                        }
                    );
                    self.push_block(
                        BlockStyle::Info,
                        detail,
                        Some("compaction".to_string()),
                        false,
                    );
                }
            }
            AgentEvent::TurnFinished {
                text,
                stop_reason,
                usage,
                cost_usd,
                ..
            } => {
                self.working = false;
                self.queued_prompts.clear();
                self.active_tool = None;
                self.turn_started = None;
                self.elapsed_secs = 0;
                self.stream_active = false;
                self.pending_tools.clear();
                self.last_stop_reason = Some(stop_reason);
                self.usage = usage;
                self.context_tokens = self
                    .last_request_prompt_tokens
                    .unwrap_or_else(|| usage.prompt_tokens().saturating_add(usage.output_tokens));
                self.cost_usd = cost_usd;
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    let already = self
                        .blocks
                        .iter()
                        .rev()
                        .take(3)
                        .any(|b| b.style == BlockStyle::Assistant && b.text.trim() == trimmed);
                    if !already {
                        self.push_block(BlockStyle::Assistant, trimmed, None, false);
                    }
                }
            }
            AgentEvent::Error { message, fatal } => {
                let title = if fatal { "fatal" } else { "error" };
                self.push_block(BlockStyle::Error, message, Some(title.to_string()), false);
                if fatal {
                    self.working = false;
                    self.turn_started = None;
                    self.elapsed_secs = 0;
                    self.stream_active = false;
                }
            }
            AgentEvent::Cancelled { .. } => {
                self.working = false;
                self.queued_prompts.clear();
                self.turn_started = None;
                self.elapsed_secs = 0;
                self.stream_active = false;
                self.push_block(BlockStyle::Notice, "cancelled", None, false);
            }
            AgentEvent::Info { message } => {
                self.push_block(BlockStyle::Info, message, None, false);
            }
            AgentEvent::MarkdownViewer {
                title,
                content,
                path,
            } => {
                self.open_markdown_viewer(title, content, path);
            }
        }
    }

    /// Find the most recent block of `style` in the current *active* streaming
    /// step (scanning backward until a `User`, `Tool`, `ToolError`, `Notice`,
    /// `Info`, `Error`, or `Image` boundary). Returns `None` when not actively
    /// streaming/working so sequential completed messages are never overwritten.
    fn find_current_step_block(&self, style: BlockStyle, active: bool) -> Option<usize> {
        if !active {
            return None;
        }
        for (idx, b) in self.blocks.iter().enumerate().rev() {
            if b.style == style {
                return Some(idx);
            }
            if !matches!(b.style, BlockStyle::Assistant | BlockStyle::Thinking) {
                break;
            }
        }
        None
    }

    fn push_message(&mut self, message: Message) {
        match message.role {
            Role::User => {
                let text = message.text();
                if text.trim().is_empty() {
                    return;
                }
                let dup = self
                    .blocks
                    .iter()
                    .rev()
                    .take(4)
                    .any(|b| b.style == BlockStyle::User && b.text.trim() == text.trim());
                if !dup {
                    self.push_block(BlockStyle::User, text, None, false);
                }
            }
            Role::System => {
                let text = message.text();
                if !text.trim().is_empty() {
                    self.push_block(BlockStyle::Notice, text, None, false);
                }
            }
            Role::Assistant => {
                let was_active = self.stream_active
                    || self.blocks.iter().rev().take(8).any(|b| b.live);
                self.stream_active = false;
                self.finalize_live_thinking();
                for b in self.blocks.iter_mut().rev().take(8) {
                    if b.live {
                        b.live = false;
                    }
                }
                for block in message.content {
                    match block {
                        ContentBlock::Text { text } => {
                            let clean = sanitize(&text);
                            if !clean.trim().is_empty() {
                                let dup = self.blocks.iter().rev().take(24).any(|b| {
                                    b.style == BlockStyle::Assistant
                                        && b.text.trim() == clean.trim()
                                });
                                if !dup {
                                    if let Some(pos) =
                                        self.find_current_step_block(BlockStyle::Assistant, was_active)
                                    {
                                        self.blocks[pos].text = clean;
                                        self.blocks[pos].live = false;
                                    } else {
                                        self.push_block(BlockStyle::Assistant, clean, None, false);
                                    }
                                }
                            }
                        }
                        ContentBlock::Thinking { thinking, .. } => {
                            let clean = sanitize(&thinking);
                            if !clean.trim().is_empty() {
                                let dup = self.blocks.iter().rev().take(24).any(|b| {
                                    b.style == BlockStyle::Thinking && b.text.trim() == clean.trim()
                                });
                                if !dup {
                                    if let Some(pos) =
                                        self.find_current_step_block(BlockStyle::Thinking, was_active)
                                    {
                                        self.blocks[pos].text = clean;
                                        self.blocks[pos].live = false;
                                    } else {
                                        self.push_block(BlockStyle::Thinking, clean, None, false);
                                    }
                                }
                            }
                        }
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => {
                            let already_shown = self.blocks.iter().rev().take(12).any(|b| {
                                matches!(b.style, BlockStyle::Tool | BlockStyle::ToolError)
                                    && (b.call_id.as_deref() == Some(id.as_str())
                                        || b.title.as_deref() == Some(name.as_str()))
                            });
                            if !already_shown {
                                self.pending_tools.push(PendingTool { call_id: id.clone() });
                                let preview = format_tool_arg_value(&name, &arguments);
                                let idx = self.push_block(
                                    BlockStyle::Tool,
                                    if preview.is_empty() {
                                        "called".to_string()
                                    } else {
                                        preview
                                    },
                                    Some(name),
                                    false,
                                );
                                self.blocks[idx].call_id = Some(id);
                            }
                        }
                        ContentBlock::ToolResult {
                            tool_name,
                            content,
                            is_error,
                            ..
                        } => {
                            // Deduplicate against live ToolFinished cards already rendered
                            // during streaming (while still showing tool results on /resume).
                            let already_shown = tool_name.as_deref().is_some_and(|tn| {
                                self.blocks.iter().rev().take(8).any(|b| {
                                    matches!(b.style, BlockStyle::Tool | BlockStyle::ToolError)
                                        && !b.live
                                        && b.title.as_deref() == Some(tn)
                                })
                            });
                            if !already_shown {
                                let style = if is_error {
                                    BlockStyle::ToolError
                                } else {
                                    BlockStyle::Tool
                                };
                                self.push_block(style, content, tool_name, false);
                            }
                        }
                        ContentBlock::Image { mime_type, data } => {
                            self.push_image_block(&mime_type, &data);
                        }
                    }
                }
            }
            Role::Tool => {
                for block in message.content {
                    match block {
                        ContentBlock::ToolResult {
                            tool_name,
                            content,
                            is_error,
                            ..
                        } => {
                            // Deduplicate against live ToolFinished cards already rendered
                            // during streaming (while still showing tool results on /resume).
                            let already_shown = tool_name.as_deref().is_some_and(|tn| {
                                self.blocks.iter().rev().take(8).any(|b| {
                                    matches!(b.style, BlockStyle::Tool | BlockStyle::ToolError)
                                        && !b.live
                                        && b.title.as_deref() == Some(tn)
                                })
                            });
                            if !already_shown {
                                let style = if is_error {
                                    BlockStyle::ToolError
                                } else {
                                    BlockStyle::Tool
                                };
                                self.push_block(style, content, tool_name, false);
                            }
                        }
                        ContentBlock::Text { text } => {
                            self.push_block(BlockStyle::Tool, text, None, false);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Timer
    // ------------------------------------------------------------------

    /// Animation & timer tick (only called while working or subagents are active).
    pub fn tick(&mut self) {
        self.anim_tick = self.anim_tick.wrapping_add(1);
        if let Some(t) = &self.toast {
            if t.is_expired(std::time::Instant::now()) {
                self.toast = None;
            }
        }
        if let Some(started) = self.turn_started {
            let secs = started.elapsed().as_secs();
            if secs > self.elapsed_secs {
                self.elapsed_secs = secs;
            }
        }
    }

    /// True when the event loop should arm the kinetic animation timer (false = 0.0% idle CPU).
    pub fn needs_animation_tick(&self) -> bool {
        self.toast.is_some()
            || self.working
            || self
                .subagents
                .iter()
                .any(|s| s.status == porcupine_core::SubagentStatus::Running)
    }

    /// Current kinetic non-emoji animation glyph + activity label for the live status strip.
    pub fn kinetic_activity(&self) -> Option<(&'static str, String)> {
        if !self.working {
            return None;
        }
        const CODING: &[&str] = &["▸▹▹▹", "▹▸▹▹", "▹▹▸▹", "▹▹▹▸", "▹▹▸▹", "▹▸▹▹"];
        const TERMINAL: &[&str] = &["▁▄▂▆", "▃▆▄▂", "▆▂▅▃", "▂▅▃▆", "▄▃▆▁", "▅▁▃▄"];
        const SEARCH: &[&str] = &["[▰▱▱▱]", "[▱▰▱▱]", "[▱▱▰▱]", "[▱▱▱▰]", "[▱▱▰▱]", "[▱▰▱▱]"];
        const THINKING: &[&str] = &["◇ ◈ ◇", "◈ ◆ ◈", "◆ ◈ ◆", "◈ ◇ ◈"];
        const SWARM: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

        let t = self.anim_tick as usize;
        if let Some(tool) = self.active_tool.as_deref() {
            if tool == "__demo__" {
                let stage = (t / 18) % 5;
                return match stage {
                    0 => Some((CODING[t % CODING.len()], "Editing (edit)".to_string())),
                    1 => Some((TERMINAL[t % TERMINAL.len()], "Running bash".to_string())),
                    2 => Some((SEARCH[t % SEARCH.len()], "Scanning (grep)".to_string())),
                    3 => Some((THINKING[t % THINKING.len()], "Reasoning".to_string())),
                    _ => Some((SWARM[t % SWARM.len()], "Coordinating subagents".to_string())),
                };
            }
            match tool {
                "bash" | "bg_list" | "bg_logs" | "bg_send_input" | "bg_kill" => {
                    Some((TERMINAL[t % TERMINAL.len()], format!("Running {tool}")))
                }
                "edit" | "write" => Some((CODING[t % CODING.len()], format!("Editing ({tool})"))),
                "grep" | "find" | "read" | "web_search" | "web_extract" | "literature" => {
                    Some((SEARCH[t % SEARCH.len()], format!("Scanning ({tool})")))
                }
                "subagent" => Some((SWARM[t % SWARM.len()], "Coordinating subagents".to_string())),
                other => Some((CODING[t % CODING.len()], format!("Using {other}"))),
            }
        } else {
            Some((THINKING[t % THINKING.len()], "Reasoning".to_string()))
        }
    }

    pub(crate) fn set_editor_inner_rect(&self, x: u16, y: u16, w: u16, h: u16) {
        self.editor_inner_rect.set(Some((x, y, w, h)));
    }

    /// Elapsed working seconds.
    #[allow(dead_code)]
    pub(crate) fn elapsed(&self) -> u64 {
        match self.turn_started {
            Some(started) => started.elapsed().as_secs().max(self.elapsed_secs),
            None => 0,
        }
    }

    pub(crate) fn usage(&self) -> Usage {
        self.usage
    }

    pub(crate) fn context_tokens(&self) -> u64 {
        self.context_tokens
    }

    pub(crate) fn context_window(&self) -> u64 {
        self.context_window
    }

    pub(crate) fn cost_usd(&self) -> f64 {
        self.cost_usd
    }

    pub(crate) fn subagent_cap(&self) -> usize {
        self.subagent_cap.max(1)
    }

    pub(crate) fn set_cursor_pos(&self, x: u16, y: u16) {
        self.cursor_pos.set(Some((x, y)));
    }

    pub(crate) fn cursor_pos(&self) -> Option<(u16, u16)> {
        self.cursor_pos.get()
    }

    /// True when the composer has no content.
    pub(crate) fn input_is_empty(&self) -> bool {
        self.input.is_empty()
    }

    /// Cursor byte offset inside the composer buffer.
    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }
}

/// Build the `/resume` picker rows from host data.
fn session_items(choices: &[SessionChoice]) -> Vec<PickerItem> {
    choices
        .iter()
        .map(|s| {
            let label = if s.preview.trim().is_empty() {
                s.id.clone()
            } else {
                format!("{} · {}", s.id, s.preview.trim())
            };
            PickerItem::new(&s.id, label)
                .with_detail(format!("{} {} msg", s.timestamp, s.message_count))
        })
        .collect()
}

/// Build the `/thinking` picker rows from the supported levels and active name.
fn thinking_items(levels: &[String], active: &str) -> Vec<PickerItem> {
    levels
        .iter()
        .map(|level| {
            let mut item = PickerItem::new(level.as_str(), level.as_str());
            if level == active {
                item = item.with_marker("●");
            }
            item
        })
        .collect()
}

/// Build the `/login` provider rows from host data.
fn provider_items(choices: &[ProviderChoice]) -> Vec<PickerItem> {
    choices
        .iter()
        .map(|p| {
            let marker = if p.configured { "✓" } else { "○" };
            let tag = if p.supports_oauth {
                "[OAuth/API key]"
            } else {
                "[API key]"
            };
            let detail = if p.configured && !p.source.is_empty() {
                p.source.clone()
            } else {
                String::new()
            };
            PickerItem::new(&p.provider, &p.provider)
                .with_marker(marker)
                .with_badge(tag)
                .with_detail(detail)
        })
        .collect()
}

/// The thinking levels offered by `/thinking`, in display order.
pub const THINKING_LEVELS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Branch glyphs used to draw the `/tree` hierarchy.
const TREE_BRANCH: &str = "├─";
const TREE_LAST: &str = "└─";

/// Build the `/tree` rows from host data, drawing the hierarchy from
/// `depth`/`parent_id` (see [`tree_prefixes`]).
fn tree_items(choices: &[TreeChoice]) -> Vec<PickerItem> {
    let prefixes = tree_prefixes(choices);
    choices
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let prefix = prefixes.get(i).map(|s| s.as_str()).unwrap_or("");
            let preview = c.preview.trim();
            let name = if preview.is_empty() {
                c.id.clone()
            } else {
                format!("{}  {}", c.id, preview)
            };
            let mut item = PickerItem::new(&c.id, format!("{prefix}{name}"));
            if c.active {
                item = item.with_marker("●");
            }
            let depth_tag = if c.depth > 0 {
                format!("[d{}] ", c.depth)
            } else {
                String::new()
            };
            item = item.with_detail(format!("{depth_tag}{}", c.timestamp));
            item
        })
        .collect()
}

/// Per-row indentation prefixes for a depth-first ordered session tree.
///
/// Every row gets `3 * depth` leading cells plus either `├─` (it has a
/// following sibling at the same depth) or `└─` (the last row of its level).
/// A single-root tree is flush left with no glyph; a multi-root tree draws
/// the glyphs so the sibling relationship is visible.
fn tree_prefixes(choices: &[TreeChoice]) -> Vec<String> {
    let roots = choices.iter().filter(|c| c.depth == 0).count();
    choices
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let depth = c.depth.min(24);
            let has_sibling = choices[i + 1..]
                .iter()
                .take_while(|n| n.depth >= depth)
                .any(|n| n.depth == depth);
            let glyph = if has_sibling { TREE_BRANCH } else { TREE_LAST };
            if depth == 0 && roots <= 1 {
                String::new()
            } else if depth == 0 {
                format!("{glyph} ")
            } else {
                format!("{}{} ", " ".repeat(3 * (depth - 1)), glyph)
            }
        })
        .collect()
}

/// Build the `/scoped-models` checklist rows: `provider/model` id, label,
/// provider badge and context-window detail (mirrors `/model`).
fn scoped_model_items(choices: &[ModelChoice]) -> Vec<PickerItem> {
    choices
        .iter()
        .map(|c| {
            let label = if c.label.is_empty() {
                c.model.clone()
            } else {
                c.label.clone()
            };
            let badge = match &c.badge {
                Some(extra) => format!("[{}] {}", c.provider, extra),
                None => format!("[{}]", c.provider),
            };
            let mut item = PickerItem::new(scoped_ref(c), label).with_badge(badge);
            if let Some(window) = c.context_window {
                item = item.with_detail(compact_tokens(window as u64));
            }
            item
        })
        .collect()
}

/// `"provider/model"` ref used by `/scoped-models` (checked rows and the
/// `SetScopedModels` intent).
fn scoped_ref(c: &ModelChoice) -> String {
    format!("{}/{}", c.provider, c.model)
}

/// Normalize pasted text: `\r\n` and lone `\r` become `\n`, and control
/// characters (other than `\n` and `\t`) are dropped.
fn normalize_paste(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push('\n');
            }
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Normalize a login-method label (`OAuth (browser)`, `oauth`, `Paste API key`,
/// `apikey`) to its stable id.
fn method_id(label: &str) -> &'static str {
    let lower = label.trim().to_ascii_lowercase();
    if lower.starts_with("oauth") {
        "oauth"
    } else {
        "apikey"
    }
}

/// Normalize text destined for the terminal: strip control characters except
/// newlines (tabs expand to four spaces).
/// Copy `text` to the system clipboard: `pbcopy` on macOS, `clip` on Windows,
/// `wl-copy` / `xclip` on Linux/X11. Mirrors the CLI helper so the cockpit and
/// the `/copy` command use the same tools.
pub(crate) fn system_clipboard_write(text: &str) -> Result<&'static str, String> {
    use std::io::Write;
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[("wl-copy", &[]), ("xclip", &["-selection", "clipboard"])]
    };
    let mut last_err = String::from("no clipboard tool found");
    for (program, args) in candidates {
        let spawned = std::process::Command::new(program)
            .args(*args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        match spawned {
            Ok(mut child) => {
                let write_ok = child
                    .stdin
                    .take()
                    .map(|mut stdin| stdin.write_all(text.as_bytes()).is_ok())
                    .unwrap_or(false);
                match child.wait() {
                    Ok(status) if write_ok && status.success() => return Ok(program),
                    Ok(status) => last_err = format!("{program} exited with {status}"),
                    Err(e) => last_err = format!("{program}: {e}"),
                }
            }
            Err(e) => last_err = format!("{program}: {e}"),
        }
    }
    Err(last_err)
}

pub(crate) fn sanitize(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            '\t' => out.push_str("    "),
            '\r' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

fn prev_boundary(s: &str, idx: usize) -> usize {
    s[..idx]
        .char_indices()
        .next_back()
        .map(|(i, _)| i)
        .unwrap_or(0)
}

fn next_boundary(s: &str, idx: usize) -> usize {
    s[idx..]
        .char_indices()
        .nth(1)
        .map(|(i, _)| idx + i)
        .unwrap_or(s.len())
}

/// Byte index inside `line` closest to the given cell column.
fn index_for_col(line: &str, col: usize) -> usize {
    let mut used = 0usize;
    for (i, c) in line.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > col {
            return i;
        }
        used += w;
    }
    line.len()
}

/// Compact one-line preview for tool arguments.
/// OpenCode-style human-readable tool argument formatting:
/// - `read` -> `~/path/file.rs [offset=70, limit=50]`
/// - `write` / `edit` -> `~/path/file.rs`
/// - `grep` -> `"pattern" in ~/path`
/// - `find` / `glob` -> `pattern in ~/path`
/// - `bash` -> clean command
fn format_tool_arg_value(tool_name: &str, value: &serde_json::Value) -> String {
    let raw = match value {
        serde_json::Value::Null => return String::new(),
        serde_json::Value::String(s) => s.trim().to_string(),
        serde_json::Value::Object(map) => {
            let s = |k: &str| map.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty());
            let u = |k: &str| map.get(k).and_then(|v| v.as_u64());
            match tool_name {
                "read" | "read_file" => {
                    let path = s("path").or_else(|| s("file_path")).unwrap_or("");
                    let mut range = Vec::new();
                    if let Some(off) = u("offset") {
                        range.push(format!("offset={off}"));
                    }
                    if let Some(lim) = u("limit") {
                        range.push(format!("limit={lim}"));
                    }
                    if range.is_empty() {
                        path.to_string()
                    } else {
                        format!("{path} [{}]", range.join(", "))
                    }
                }
                "write" | "write_file" | "edit" | "edit_file" => {
                    s("path").or_else(|| s("file_path")).unwrap_or("").to_string()
                }
                "grep" => {
                    let pat = s("pattern").or_else(|| s("query")).unwrap_or("");
                    let path = s("path").or_else(|| s("dir"));
                    match (pat.is_empty(), path) {
                        (false, Some(p)) => format!("\"{pat}\" in {p}"),
                        (false, None) => format!("\"{pat}\""),
                        (true, Some(p)) => p.to_string(),
                        (true, None) => String::new(),
                    }
                }
                "find" | "glob" => {
                    let pat = s("pattern").or_else(|| s("glob")).unwrap_or("*");
                    let path = s("path").or_else(|| s("dir"));
                    match path {
                        Some(p) => format!("{pat} in {p}"),
                        None => pat.to_string(),
                    }
                }
                "bash" => s("command").or_else(|| s("cmd")).unwrap_or("").to_string(),
                "show_markdown" => s("title")
                    .or_else(|| s("path"))
                    .unwrap_or("Markdown")
                    .to_string(),
                _ => {
                    let preferred = [
                        "path",
                        "file_path",
                        "command",
                        "cmd",
                        "query",
                        "pattern",
                        "url",
                        "prompt",
                        "id",
                        "name",
                    ];
                    preferred
                        .iter()
                        .find_map(|k| s(k))
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string())
                }
            }
        }
        other => other.to_string(),
    };
    clean_tool_arg_text(&raw)
}

fn format_tool_arg_str(tool_name: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            return format_tool_arg_value(tool_name, &val);
        }
    }
    clean_tool_arg_text(trimmed)
}

fn clean_tool_arg_text(raw: &str) -> String {
    let collapsed = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let shortened = if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            collapsed.replace(&home, "~")
        } else {
            collapsed
        }
    } else {
        collapsed
    };
    textwrap::truncate_ellipsis(&shortened, 110).0
}

#[allow(dead_code)]
fn arguments_preview_value(value: &serde_json::Value) -> String {
    format_tool_arg_value("", value)
}

/// One compact `[trace] ...` row for an [`AgentEvent`], or `None` for events
/// that carry no useful trace signal.
///
/// `/trace` turns the raw runtime event stream into visible transcript rows so
/// a live session can be diagnosed from the cockpit alone. Every row is a
/// `Notice` block, so it obeys the same `MAX_BLOCKS` bound as the rest of the
/// transcript.
fn trace_line(event: &AgentEvent) -> Option<String> {
    let line = match event {
        AgentEvent::TurnStarted { .. } => "[trace] turn started".to_string(),
        AgentEvent::Stream(ev) => match ev {
            StreamEvent::TextDelta { .. } => "[trace] text delta".to_string(),
            StreamEvent::ThinkingDelta { .. } => "[trace] thinking delta".to_string(),
            StreamEvent::ToolCallStart { name, .. } => {
                format!("[trace] tool_call <{name}>")
            }
            StreamEvent::ToolCallDelta { .. } => return None,
            StreamEvent::ToolCallEnd { name, .. } => {
                format!("[trace] tool_call_end <{name}>")
            }
            StreamEvent::Usage {
                input_tokens,
                output_tokens,
                ..
            } => format!("[trace] usage in={input_tokens} out={output_tokens}"),
            StreamEvent::Done { stop_reason } => {
                format!("[trace] done {stop_reason}")
            }
            StreamEvent::Error { message, .. } => {
                format!("[trace] stream error: {message}")
            }
        },
        AgentEvent::Message { message } => {
            format!("[trace] message {:?}", message.role).to_ascii_lowercase()
        }
        AgentEvent::ToolStarted { name, .. } => format!("[trace] tool_start {name}"),
        AgentEvent::ToolFinished {
            name,
            is_error,
            duration_ms,
            ..
        } => format!(
            "[trace] tool_finished {name} {}{}",
            if *is_error { "error" } else { "ok" },
            if *duration_ms > 0 {
                format!(" {duration_ms}ms")
            } else {
                String::new()
            }
        ),
        AgentEvent::PlanUpdated { plan } => {
            format!("[trace] plan updated ({} steps)", plan.steps.len())
        }
        AgentEvent::SubagentUpdated { run } => {
            format!("[trace] subagent {} {:?}", run.name, run.status)
        }
        AgentEvent::SubagentsUpdated { runs } => {
            format!("[trace] subagents {}", runs.len())
        }
        AgentEvent::UsageUpdated { cost_usd, .. } => {
            format!("[trace] cost ${cost_usd:.4}")
        }
        AgentEvent::Compaction {
            pruned_entries,
            tokens_before,
            tokens_after,
            ..
        } => format!(
            "[trace] compact {} -> {} tokens ({pruned_entries} pruned)",
            compact_tokens(*tokens_before),
            compact_tokens(*tokens_after)
        ),
        AgentEvent::TurnFinished {
            stop_reason,
            usage,
            cost_usd,
            ..
        } => format!(
            "[trace] turn finished {stop_reason} ({} -> {} tokens, ${cost_usd:.4})",
            usage.input_tokens, usage.output_tokens
        ),
        AgentEvent::Error { message, fatal } => format!(
            "[trace] error{}: {message}",
            if *fatal { " fatal" } else { "" }
        ),
        AgentEvent::Cancelled { .. } => "[trace] cancelled".to_string(),
        AgentEvent::Info { message } => format!("[trace] info: {message}"),
        AgentEvent::MarkdownViewer { title, .. } => format!("[trace] markdown viewer: {title}"),
    };
    Some(line)
}

pub(crate) fn compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}m", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Style for a subagent status glyph.
pub(crate) fn subagent_style(status: porcupine_core::SubagentStatus) -> ratatui::style::Style {
    use crate::theme;
    match status {
        porcupine_core::SubagentStatus::Running => theme::accent(),
        porcupine_core::SubagentStatus::Done => theme::success(),
        porcupine_core::SubagentStatus::Failed => theme::error(),
        porcupine_core::SubagentStatus::Queued | porcupine_core::SubagentStatus::Cancelled => {
            theme::muted()
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Move backward to the start of the previous word (macOS/Emacs word jump).
pub(crate) fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let mut pos = cursor.min(s.len());
    while pos > 0 {
        let prev = prev_boundary(s, pos);
        let ch = s[prev..pos].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    while pos > 0 {
        let prev = prev_boundary(s, pos);
        let ch = s[prev..pos].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        pos = prev;
    }
    pos
}

/// Move forward to the end of the next word.
pub(crate) fn next_word_boundary(s: &str, cursor: usize) -> usize {
    let mut pos = cursor.min(s.len());
    let len = s.len();
    while pos < len {
        let next = next_boundary(s, pos);
        let ch = s[pos..next].chars().next().unwrap_or(' ');
        if is_word_char(ch) {
            break;
        }
        pos = next;
    }
    while pos < len {
        let next = next_boundary(s, pos);
        let ch = s[pos..next].chars().next().unwrap_or(' ');
        if !is_word_char(ch) {
            break;
        }
        pos = next;
    }
    pos
}

/// Strip quotes and shell backslash-escapes added by macOS Terminal drag-and-drop.
fn unescape_dropped_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('\'').trim_matches('"');
    let mut out = String::with_capacity(trimmed.len());
    let mut chars = trimmed.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(&next) = chars.peek() {
                if matches!(next, ' ' | '(' | ')' | '[' | ']' | '&' | '\'' | '"') {
                    out.push(next);
                    chars.next();
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

/// True if `path` points to an existing local image file.
fn is_existing_image_path(path: &str) -> bool {
    if path.contains('\n') || path.is_empty() {
        return false;
    }
    let p = std::path::Path::new(path);
    let is_img_ext = p
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"));
    is_img_ext && p.is_file()
}

/// Extract the body of a fenced code block inside `markdown` matching the
/// clicked header line (e.g. `┃ rust   copy`), falling back to the first fence.
fn extract_fenced_code_near(markdown: &str, clicked_header: &str) -> Option<String> {
    let lang_hint = clicked_header
        .trim()
        .strip_prefix("┃ ")
        .unwrap_or(clicked_header)
        .strip_suffix("copy")
        .unwrap_or(clicked_header)
        .trim()
        .to_ascii_lowercase();
    let mut blocks: Vec<(String, String)> = Vec::new();
    let mut in_fence = false;
    let mut cur_lang = String::new();
    let mut cur_body: Vec<&str> = Vec::new();
    for line in markdown.lines() {
        let trimmed = line.trim_start();
        if !in_fence {
            if let Some(rest) = trimmed.strip_prefix("```") {
                in_fence = true;
                cur_lang = rest
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_lowercase();
                cur_body.clear();
            }
        } else if trimmed.starts_with("```") {
            in_fence = false;
            blocks.push((cur_lang.clone(), cur_body.join("\n")));
        } else {
            cur_body.push(line);
        }
    }
    if in_fence && !cur_body.is_empty() {
        blocks.push((cur_lang, cur_body.join("\n")));
    }
    if !lang_hint.is_empty() {
        if let Some((_, body)) = blocks.iter().find(|(l, _)| l == &lang_hint) {
            return Some(body.clone());
        }
    }
    blocks.into_iter().next().map(|(_, body)| body)
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}
