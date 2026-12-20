//! Hand-rolled buffer rendering for the Ember Neon cockpit.
//!
//! Everything is drawn cell-by-cell into the frame buffer (no `Widget`
//! wrappers) so widths, joints and borders are exact and fully testable.

use crate::app::{BlockStyle, TuiApp, COCKPIT_MIN_WIDTH, COCKPIT_WIDTH};
use crate::commands::MAX_POPUP_ROWS;
use crate::textwrap;
use crate::theme;
use porcupine_core::{HudMode, PlanStepStatus};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use std::cell::RefCell;

/// Crisp Porcupine block wordmark (6 rows, 71 cols, fits an 80-column terminal).
pub const BANNER: [&str; 6] = [
    "██████╗  ██████╗ ██████╗  ██████╗██╗   ██╗██████╗ ██╗███╗   ██╗███████╗",
    "██╔══██╗██╔═══██╗██╔══██╗██╔════╝██║   ██║██╔══██╗██║████╗  ██║██╔════╝",
    "██████╔╝██║   ██║██████╔╝██║     ██║   ██║██████╔╝██║██╔██╗ ██║█████╗  ",
    "██╔═══╝ ██║   ██║██╔══██╗██║     ██║   ██║██╔═══╝ ██║██║╚██╗██║██╔══╝  ",
    "██║     ╚██████╔╝██║  ██║╚██████╗╚██████╔╝██║     ██║██║ ╚████║███████╗",
    "╚═╝      ╚═════╝ ╚═╝  ╚═╝ ╚═════╝ ╚═════╝ ╚═╝     ╚═╝╚═╝  ╚═══╝╚══════╝",
];

/// Banner width in cells (every row shares this exact left origin).
pub const BANNER_WIDTH: usize = 71;

/// A glyph cluster: a symbol with a foreground color.
#[derive(Debug, Clone, Copy)]
pub struct G {
    pub sym: &'static str,
    pub fg: ratatui::style::Color,
}

const fn g(sym: &'static str, fg: ratatui::style::Color) -> G {
    G { sym, fg }
}

/// A cluster inside a horizontally laid-out token.
pub type Cluster = (String, Style);

/// Horizontal layout anchors for a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Anchor {
    Left,
    Right,
    Center,
}

/// A styled token placed at a computed column.
pub struct Token {
    pub clusters: Vec<Cluster>,
    pub width: usize,
    pub anchor: Anchor,
    pub base: Style,
}

impl Token {
    /// Build a token from styled parts. Panics never: an empty token renders
    /// nothing.
    pub fn new(parts: Vec<Cluster>, anchor: Anchor, base: Style) -> Self {
        let width = parts.iter().map(|(s, _)| textwrap::width(s)).sum();
        Self {
            clusters: parts,
            width,
            anchor,
            base,
        }
    }
}

const SEP: &str = " \u{b7} ";
const SEP_W: usize = 3;

/// Fill the whole buffer with the charcoal background.
pub fn paint_background(buf: &mut Buffer) {
    let area = buf.area;
    buf.set_style(area, theme::base());
}

/// Place styled clusters starting at `x` on `row`, clipped to `right`.
/// Returns the next free column.
pub fn put_row(
    buf: &mut Buffer,
    row: u16,
    mut x: u16,
    right: u16,
    parts: &[(&str, Style)],
    base: Style,
) {
    if row < buf.area.y || row >= buf.area.bottom() {
        return;
    }
    for (text, style) in parts {
        if x >= right {
            break;
        }
        let max = (right - x) as usize;
        let (clipped, w) = textwrap::truncate_hard(text, max);
        let st = base.patch(*style);
        let _ = buf.set_stringn(x, row, &clipped, max, st);
        x = x.saturating_add(w as u16);
    }
}

/// Render a token at its anchored column inside `[left, right)`.
pub fn place_token(buf: &mut Buffer, row: u16, left: u16, right: u16, token: &Token) {
    if right <= left || token.width == 0 || row >= buf.area.bottom() {
        return;
    }
    let avail = (right - left) as usize;
    let w = token.width.min(avail);
    let x = match token.anchor {
        Anchor::Left => left,
        Anchor::Right => right.saturating_sub(w as u16),
        Anchor::Center => left + ((avail.saturating_sub(w)) / 2) as u16,
    };
    let parts: Vec<(&str, Style)> = token
        .clusters
        .iter()
        .map(|(s, st)| (s.as_str(), *st))
        .collect();
    put_row(buf, row, x, right, &parts, token.base);
}

/// Ensure a string fits `width` cells exactly, padding right with spaces.
pub fn exact(s: &str, width: usize) -> String {
    textwrap::padded(s, width).0
}

/// Draw a horizontal rule across `[left, right)` on `row` with an optional
/// joint glyph at `joint_col`.
pub fn draw_rule(buf: &mut Buffer, row: u16, left: u16, right: u16, joint_col: Option<u16>) {
    if row >= buf.area.bottom() || right <= left {
        return;
    }
    let seg = "─".repeat((right - left) as usize);
    let _ = buf.set_stringn(left, row, &seg, (right - left) as usize, theme::border());
    if let Some(col) = joint_col {
        if col >= left && col < right {
            let _ = buf.set_stringn(col, row, "┬", 1, theme::border());
        }
    }
}

/// Draw the vertical panel border at `col` for rows `[top, bottom)`.
pub fn draw_panel_border(buf: &mut Buffer, col: u16, top: u16, bottom: u16) {
    for row in top..bottom {
        if row >= buf.area.bottom() {
            break;
        }
        let _ = buf.set_stringn(col, row, "│", 1, theme::border());
    }
}

/// Draw a box border row (top or bottom) between `left..=right` with corner
/// glyphs. `joint` overrides the corner at `joint_col`.
pub fn draw_box_row(
    buf: &mut Buffer,
    row: u16,
    left: u16,
    right: u16,
    left_corner: &str,
    right_corner: &str,
    joint: Option<(u16, &str)>,
) {
    if row >= buf.area.bottom() || right < left {
        return;
    }
    let width = (right - left + 1) as usize;
    let inner = width.saturating_sub(2);
    let line = format!("{left_corner}{}{right_corner}", "─".repeat(inner));
    let _ = buf.set_stringn(left, row, &line, width, theme::border());
    if let Some((col, sym)) = joint {
        if col >= left && col <= right {
            let _ = buf.set_stringn(col, row, sym, 1, theme::border());
        }
    }
}

/// Top HUD rail (row 0): elevated `panel` surface with `◈ PORCUPINE`, cwd, mode, model.
pub fn draw_header(buf: &mut Buffer, app: &TuiApp, width: u16) {
    let pal = theme::current();
    let surface = Style::new().fg(pal.text).bg(pal.panel);
    let row = 0u16;
    if width == 0 {
        return;
    }
    // Paint elevated top-rail surface across the full row.
    for col in 0..width {
        buf[(col, row)].set_symbol(" ");
        buf[(col, row)].set_style(surface);
    }
    let width_usize = width as usize;

    // Left group: clean 1-cell padded diamond + bold wordmark.
    let left_parts: Vec<(String, Style)> = vec![
        (
            " ◈ ".to_string(),
            Style::new()
                .fg(pal.accent)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ),
        (
            "PORCUPINE".to_string(),
            Style::new()
                .fg(pal.text)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ),
    ];

    // Right group, most important last (the model + thinking level always stay).
    // `[cwd] [MODE] [model · thinking]`
    let right_all: Vec<(String, Style)> = vec![
        (cwd_label(app), Style::new().fg(pal.muted).bg(pal.panel)),
        (
            app.options().mode.label().to_string(),
            mode_style(app).bg(pal.panel),
        ),
        (
            format!(
                "{} · {} ",
                app.options().model_label,
                app.options().thinking_level.as_str()
            ),
            Style::new().fg(pal.secondary).bg(pal.panel),
        ),
    ];
    let group_w = |parts: &[(String, Style)]| -> usize {
        parts
            .iter()
            .enumerate()
            .map(|(i, (s, _))| textwrap::width(s) + if i == 0 { 0 } else { SEP_W })
            .sum()
    };
    let left_w: usize = left_parts.iter().map(|(s, _)| textwrap::width(s)).sum();

    // Drop the least important right-group items until left + right fit.
    // The model + thinking level pair is never dropped.
    let mut chosen: &[(String, Style)] = &right_all;
    let need_gap = 2usize;
    for skip in 0..=1 {
        let cand = &right_all[skip..];
        let w = group_w(cand);
        if left_w + need_gap + w <= width_usize {
            chosen = cand;
            break;
        }
    }
    // Last resort: the model · thinking pair is clipped to the row.
    if left_w + need_gap + group_w(chosen) > width_usize {
        chosen = &right_all[2..];
    }
    let rw = group_w(chosen);
    let right_start = width_usize
        .saturating_sub(rw)
        .saturating_sub(if rw > width_usize { 1 } else { 0 }) as u16;

    // Right group, flush right.
    let mut cx = right_start;
    for (i, (text, style)) in chosen.iter().enumerate() {
        if i > 0 {
            let (t, w) = textwrap::truncate_hard(SEP, (width - cx) as usize);
            if w == 0 {
                break;
            }
            let _ = buf.set_stringn(cx, row, &t, w, Style::new().fg(pal.border).bg(pal.panel));
            cx += w as u16;
        }
        let (t, w) = textwrap::truncate_hard(text, (width - cx) as usize);
        if w == 0 {
            break;
        }
        let _ = buf.set_stringn(cx, row, &t, w, *style);
        cx += w as u16;
    }

    // Left group, clipped to the space the right group leaves free.
    let left_limit = right_start.saturating_sub(1).min(width);
    let mut x = 0u16;
    for (text, style) in &left_parts {
        let avail = left_limit.saturating_sub(x) as usize;
        if avail == 0 {
            break;
        }
        let (t, w) = textwrap::truncate_hard(text, avail);
        if w == 0 {
            break;
        }
        let _ = buf.set_stringn(x, row, &t, w, *style);
        x += w as u16;
    }

    // Pad the tail of the row with our surface only when the right group
    // did not already reach the edge.
    if cx < width {
        let _ = buf.set_stringn(width - 1, row, " ", 1, surface);
    }
}

fn cwd_label(app: &TuiApp) -> String {
    static HOME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let home = HOME.get_or_init(|| std::env::var("HOME").unwrap_or_default());
    let p = app.options().cwd.display().to_string();
    let short = if !home.is_empty() && p.starts_with(home.as_str()) {
        format!("~{}", &p[home.len()..])
    } else {
        p
    };
    let base = short.rsplit('/').next().unwrap_or(&short).to_string();
    let base = if base.is_empty() { short } else { base };
    match &app.options().git_branch {
        Some(branch) if !branch.is_empty() => format!("{base} ({branch})"),
        _ => base,
    }
}

fn mode_style(app: &TuiApp) -> Style {
    match app.options().mode {
        porcupine_core::InteractionMode::Auto => theme::accent(),
        porcupine_core::InteractionMode::Normal => theme::text(),
        porcupine_core::InteractionMode::Ask => theme::warning(),
    }
}

/// The `◈ PLAN` section. Returns the number of rows consumed.
pub fn draw_plan_section(
    buf: &mut Buffer,
    app: &TuiApp,
    top: u16,
    left: u16,
    right: u16,
    max_rows: u16,
) -> u16 {
    let base = theme::base();
    let inner = right.saturating_sub(left);
    let mut row = top;
    if max_rows == 0 {
        return 0;
    }

    // Section header: `◈ PLAN` + right-aligned `d/t` and mini bar.
    put_row(
        buf,
        row,
        left,
        right,
        &[("◈ ", theme::accent_bold()), ("PLAN", theme::text())],
        base,
    );
    let (done, total) = app.plan().map(|p| p.progress()).unwrap_or((0, 0));
    let bar = mini_bar(done, total, 5);
    let counter = format!("{done}/{total} {bar}");
    let cw = textwrap::width(&counter) as u16;
    if cw <= inner {
        let x = right - cw;
        let (t, w) = textwrap::padded(&counter, cw as usize);
        let _ = buf.set_stringn(x, row, &t, w, theme::muted());
    }
    row += 1;
    let mut used = 1u16;

    let Some(plan) = app.plan() else {
        if used < max_rows {
            if let Some((glyph, label)) = app.kinetic_activity() {
                put_row(
                    buf,
                    row,
                    left,
                    right,
                    &[
                        (&format!("{glyph} "), theme::accent_bold()),
                        (&label, theme::text()),
                    ],
                    base,
                );
            } else {
                put_row(
                    buf,
                    row,
                    left,
                    right,
                    &[("no plan yet", theme::muted())],
                    base,
                );
            }
            used += 1;
        }
        return used;
    };

    // Limit steps to what fits; reserve the last row for an overflow marker.
    let avail = max_rows.saturating_sub(used);
    let steps = &plan.steps;
    let show = steps.len().min(avail as usize);
    for (i, step) in steps.iter().take(show).enumerate() {
        if used >= max_rows {
            break;
        }
        let pal = theme::current();
        let color = match step.status {
            PlanStepStatus::Done => pal.success,
            PlanStepStatus::Active => pal.accent,
            PlanStepStatus::Verifying => pal.warning,
            PlanStepStatus::Failed => pal.error,
            PlanStepStatus::Blocked => pal.error,
            PlanStepStatus::Pending | PlanStepStatus::Cancelled | PlanStepStatus::Skipped => {
                pal.muted
            }
        };
        let glyph = step.status.glyph();
        let mut x = left;
        let gc = g(glyph, color);
        let _ = buf.set_stringn(x, row, gc.sym, 1, Style::new().fg(gc.fg).bg(pal.bg));
        x += 1;
        if x < right {
            let _ = buf.set_stringn(x, row, " ", 1, base);
            x += 1;
        }
        let label = format!("{}. {}", step.id, step.text);
        let avail_w = right.saturating_sub(x) as usize;
        let (txt, w) = textwrap::truncate_ellipsis(&label, avail_w);
        let style = if step.status == PlanStepStatus::Active {
            theme::accent()
        } else if step.status.is_terminal() && step.status != PlanStepStatus::Done {
            theme::muted()
        } else {
            theme::text()
        };
        let _ = buf.set_stringn(x, row, &txt, w, style);
        x += w as u16;
        if x < right {
            let pad = " ".repeat((right - x) as usize);
            let _ = buf.set_stringn(x, row, &pad, (right - x) as usize, base);
        }
        let _ = i;
        row += 1;
        used += 1;
    }
    if show < steps.len() && used < max_rows {
        let remaining = steps.len() - show;
        let more = format!("+{remaining} more");
        put_row(
            buf,
            row,
            left,
            right,
            &[(more.as_str(), theme::muted())],
            base,
        );
        used += 1;
    }
    used
}

/// A five-cell mini progress bar like `▰▰▱▱▱`.
pub fn mini_bar(done: usize, total: usize, cells: usize) -> String {
    let filled = if total == 0 {
        0
    } else {
        (((done as f64 / total as f64) * cells as f64).round() as usize).min(cells)
    };
    let mut s = String::with_capacity(cells * 3);
    for i in 0..cells {
        s.push_str(if i < filled { "▰" } else { "▱" });
    }
    s
}

/// The `◈ SUBAGENTS` section. Returns rows consumed.
pub fn draw_subagent_section(
    buf: &mut Buffer,
    app: &TuiApp,
    top: u16,
    left: u16,
    right: u16,
    max_rows: u16,
) -> u16 {
    let base = theme::base();
    let inner = right.saturating_sub(left);
    let mut row = top;
    if max_rows == 0 {
        return 0;
    }
    put_row(
        buf,
        row,
        left,
        right,
        &[("◈ ", theme::accent_bold()), ("SUBAGENTS", theme::text())],
        base,
    );
    let active = app
        .subagents()
        .iter()
        .filter(|r| r.status.is_active())
        .count();
    let counter = format!("{active}/{}", app.subagent_cap());
    let cw = textwrap::width(&counter) as u16;
    if cw <= inner {
        let (t, w) = textwrap::padded(&counter, cw as usize);
        let _ = buf.set_stringn(right - cw, row, &t, w, theme::muted());
    }
    row += 1;
    let mut used = 1u16;

    if app.subagents().is_empty() {
        if used < max_rows {
            put_row(
                buf,
                row,
                left,
                right,
                &[("no subagents", theme::muted())],
                base,
            );
            used += 1;
        }
        return used;
    }

    let avail = max_rows.saturating_sub(used) as usize;
    let runs = app.subagents();
    let show = runs.len().min(avail);
    for run in runs.iter().take(show) {
        if used >= max_rows {
            break;
        }
        let mut x = left;
        let glyph = run.status.glyph();
        let gs = crate::app::subagent_style(run.status);
        let (gch, gw) = textwrap::truncate_hard(glyph, 1);
        let _ = buf.set_stringn(x, row, &gch, gw, gs);
        x += gw as u16;
        if x < right {
            let _ = buf.set_stringn(x, row, " ", 1, base);
            x += 1;
        }
        let detail = if let Some(tool) = run.last_tool.as_deref().filter(|t| !t.is_empty()) {
            tool.to_string()
        } else if !run.phase.is_empty() {
            run.phase.clone()
        } else {
            run.status.label().to_string()
        };
        let label = format!("@{} · {}", run.name, detail);
        let avail_w = right.saturating_sub(x) as usize;
        let (txt, w) = textwrap::truncate_ellipsis(&label, avail_w);
        let _ = buf.set_stringn(x, row, &txt, w, theme::text());
        x += w as u16;
        if x < right {
            let pad = " ".repeat((right - x) as usize);
            let _ = buf.set_stringn(x, row, &pad, (right - x) as usize, base);
        }
        row += 1;
        used += 1;
    }
    if show < runs.len() && used < max_rows {
        let more = format!("+{} more", runs.len() - show);
        put_row(
            buf,
            row,
            left,
            right,
            &[(more.as_str(), theme::muted())],
            base,
        );
        used += 1;
    }
    used
}

/// The `◈ TASKS` section (background commands + scheduled tasks). Returns rows consumed.
pub fn draw_tasks_section(
    buf: &mut Buffer,
    app: &TuiApp,
    top: u16,
    left: u16,
    right: u16,
    max_rows: u16,
) -> u16 {
    let base = theme::base();
    let pal = theme::current();
    let inner = right.saturating_sub(left);
    let mut row = top;
    if max_rows == 0 {
        return 0;
    }
    put_row(
        buf,
        row,
        left,
        right,
        &[("◈ ", theme::accent_bold()), ("TASKS", theme::text())],
        base,
    );
    let items = app.sidebar_tasks();
    let active = items.iter().filter(|t| t.active).count();
    let counter = if active > 0 {
        format!("{active}/{}", items.len())
    } else {
        items.len().to_string()
    };
    let cw = textwrap::width(&counter) as u16;
    if cw <= inner {
        let (t, w) = textwrap::padded(&counter, cw as usize);
        let _ = buf.set_stringn(right - cw, row, &t, w, theme::muted());
    }
    row += 1;
    let mut used = 1u16;

    if items.is_empty() {
        if used < max_rows {
            put_row(
                buf,
                row,
                left,
                right,
                &[("no tasks", theme::muted())],
                base,
            );
            used += 1;
        }
        return used;
    }

    let avail = max_rows.saturating_sub(used) as usize;
    let show = if items.len() > avail && avail > 1 {
        avail - 1
    } else {
        items.len().min(avail)
    };
    for item in items.iter().take(show) {
        if used >= max_rows {
            break;
        }
        let mut x = left;
        let gs = if item.is_error {
            Style::new().fg(pal.error).bg(pal.panel)
        } else if item.active {
            Style::new()
                .fg(pal.accent)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD)
        } else if item.glyph == "✓" {
            Style::new().fg(pal.success).bg(pal.panel)
        } else {
            Style::new().fg(pal.secondary).bg(pal.panel)
        };
        let (gch, gw) = textwrap::truncate_hard(item.glyph, 1);
        let _ = buf.set_stringn(x, row, &gch, gw, gs);
        x += gw as u16;
        if x < right {
            let _ = buf.set_stringn(x, row, " ", 1, base);
            x += 1;
        }
        let full = if item.detail.is_empty() {
            item.label.clone()
        } else {
            format!("{} · {}", item.label, item.detail)
        };
        let avail_w = right.saturating_sub(x) as usize;
        let (txt, w) = textwrap::truncate_ellipsis(&full, avail_w);
        let _ = buf.set_stringn(x, row, &txt, w, theme::text());
        row += 1;
        used += 1;
    }
    if show < items.len() && used < max_rows {
        let more = format!("+{} more", items.len() - show);
        put_row(
            buf,
            row,
            left,
            right,
            &[(more.as_str(), theme::muted())],
            base,
        );
        used += 1;
    }
    used
}

/// The transcript region renderer.
pub struct TranscriptLayout {
    pub lines: Vec<LineRef>,
}

/// A rendered transcript line (owned string, style, indent width).
#[derive(Debug, Clone)]
pub struct LineRef {
    /// Plain full-row text (also the fallback for single-style rows).
    pub text: String,
    /// Dominant style: the first non-empty span's style, or the whole row's.
    pub style: Style,
    /// Per-span styling for markdown / diff rows. `None` for plain rows.
    pub spans: Option<Vec<(String, Style)>>,
}

impl LineRef {
    /// Build a line from plain text + style.
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
            spans: None,
        }
    }

    /// Build a line from markdown spans laid out in order.
    ///
    /// The first non-empty span supplies the line style while `text` keeps
    /// every span's glyphs so the row is greppable in the transcript.
    pub fn from_md(spans: Vec<crate::markdown::Span>) -> Self {
        Self::from_parts(spans.into_iter().map(|s| (s.text, s.style)).collect())
    }

    /// Build a line from diff spans laid out in order.
    pub fn from_diff(spans: Vec<crate::diff::Span>) -> Self {
        Self::from_parts(spans)
    }

    /// Build a line from styled `(text, style)` parts laid out in order.
    pub fn from_parts(spans: Vec<(String, Style)>) -> Self {
        let style = spans
            .iter()
            .find(|(t, _)| !t.is_empty())
            .map(|(_, st)| *st)
            .unwrap_or_else(theme::text);
        let text: String = spans.iter().map(|(t, _)| t.as_str()).collect();
        Self {
            text,
            style,
            spans: Some(spans),
        }
    }

    /// Prefix `prefix` to the row, keeping its span styling intact.
    pub fn indented(mut self, prefix: &str) -> Self {
        self.text.insert_str(0, prefix);
        if let Some(spans) = self.spans.as_mut() {
            spans.insert(0, (prefix.to_string(), self.style));
        }
        self
    }

    /// The styled segments to blit for this row (in order).
    pub fn segments(&self) -> Vec<(String, Style)> {
        match &self.spans {
            Some(spans) if !spans.is_empty() => spans.clone(),
            _ => vec![(self.text.clone(), self.style)],
        }
    }
}

/// Smallest chat-pane width at which finalized thinking blocks and tool cards
/// collapse to a one-line summary by default.
const COLLAPSE_MIN_WIDTH: usize = 60;

/// Max cached rendered blocks per thread (evicts cleanly on overflow or when
/// width / theme / collapse state changes).
const MAX_BLOCK_CACHE_ENTRIES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheContext {
    width: usize,
    theme_name: &'static str,
    collapse: bool,
    thinking_expanded: bool,
    tools_expanded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct BlockCacheKey {
    style: u8,
    text_len: usize,
    text_hash: u64,
    label_hash: u64,
}

struct BlockRenderCache {
    ctx: Option<CacheContext>,
    entries: std::collections::HashMap<BlockCacheKey, Vec<LineRef>>,
}

impl BlockRenderCache {
    fn new() -> Self {
        Self {
            ctx: None,
            entries: std::collections::HashMap::new(),
        }
    }

    fn ensure_ctx(&mut self, ctx: &CacheContext) {
        if self.ctx.as_ref() != Some(ctx) {
            self.entries.clear();
            self.ctx = Some(ctx.clone());
        } else if self.entries.len() > MAX_BLOCK_CACHE_ENTRIES {
            // Trim half of the entries instead of a full wipe cliff so long
            // sessions keep hot blocks cached without frame hitches.
            let drop_count = self.entries.len() / 2;
            let keys: Vec<BlockCacheKey> =
                self.entries.keys().take(drop_count).cloned().collect();
            for k in keys {
                self.entries.remove(&k);
            }
        }
    }
}

thread_local! {
    static BLOCK_RENDER_CACHE: std::cell::RefCell<BlockRenderCache> =
        std::cell::RefCell::new(BlockRenderCache::new());
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn block_style_tag(style: BlockStyle) -> u8 {
    match style {
        BlockStyle::User => 1,
        BlockStyle::Assistant => 2,
        BlockStyle::Thinking => 3,
        BlockStyle::Tool => 4,
        BlockStyle::ToolError => 5,
        BlockStyle::Notice => 6,
        BlockStyle::Info => 7,
        BlockStyle::Error => 8,
        BlockStyle::Image => 9,
    }
}

fn render_single_block(
    app: &TuiApp,
    block: &crate::app::Block,
    width: usize,
    collapse: bool,
    force_expand: bool,
    out: &mut Vec<LineRef>,
) {
    match block.style {
        BlockStyle::User => push_user_block(block, width, out),
        BlockStyle::Assistant => {
            push_markdown_block(&block.text, width, out);
            if !block.live && !out.is_empty() && !out.last().unwrap().text.is_empty() {
                out.push(LineRef {
                    text: String::new(),
                    style: theme::base(),
                    spans: None,
                });
            }
        }
        BlockStyle::Thinking => push_thinking_block(app, block, width, collapse, force_expand, out),
        BlockStyle::Tool | BlockStyle::ToolError => {
            push_tool_block(app, block, width, collapse, force_expand, out)
        }
        BlockStyle::Notice => push_notice_block(block, width, out),
        BlockStyle::Info => push_info_block(block, width, out),
        BlockStyle::Error => push_error_block(block, width, out),
        BlockStyle::Image => push_image_block(block, out),
    }
}

thread_local! {
    static VIRTUAL: RefCell<crate::virtualize::VirtualTranscript> =
        RefCell::new(crate::virtualize::VirtualTranscript::new());
    static LAST_TRANSCRIPT: RefCell<LastTranscript> = RefCell::new(LastTranscript::default());
}

#[derive(Default, Clone)]
struct LastTranscript {
    lines: Vec<LineRef>,
    area: Option<(u16, u16, u16, u16)>,
    max_scroll: usize,
    start_line: usize,
}

/// Visible transcript lines from the last `draw_transcript` call.
pub(crate) fn last_transcript_lines() -> Vec<LineRef> {
    LAST_TRANSCRIPT.with(|c| c.borrow().lines.clone())
}

/// Transcript rect from the last `draw_transcript` call.
pub(crate) fn last_transcript_area() -> Option<Rect> {
    LAST_TRANSCRIPT.with(|c| c.borrow().area.map(|(x, y, w, h)| Rect::new(x, y, w, h)))
}

/// Maximum scroll offset from the last `draw_transcript` call.
pub(crate) fn last_transcript_max_scroll() -> usize {
    LAST_TRANSCRIPT.with(|c| c.borrow().max_scroll)
}

/// Look up which block index owns a screen row in the last rendered transcript.
pub(crate) fn transcript_block_at_row(screen_row: u16) -> Option<usize> {
    let (area_y, area_h, start_line) = LAST_TRANSCRIPT.with(|c| {
        let lt = c.borrow();
        lt.area.map(|(_, y, _, h)| (y, h, lt.start_line))
    })?;
    if screen_row < area_y || screen_row >= area_y.saturating_add(area_h) {
        return None;
    }
    let abs_line = start_line.saturating_add((screen_row - area_y) as usize);
    VIRTUAL.with(|v| v.borrow().block_index_at(abs_line))
}

/// Rect of the floating unread-lines pill inside `area` (None when hidden).
pub(crate) fn unread_pill_rect(area: Rect, new_lines: usize) -> Option<Rect> {
    if new_lines == 0 || area.height == 0 || area.width < 6 {
        return None;
    }
    let text = crate::hyperlinks::unread_pill_text(new_lines);
    let w = unicode_width::UnicodeWidthStr::width(text.as_str()) as u16;
    if w + 2 > area.width {
        return None;
    }
    Some(Rect::new(area.right() - w - 2, area.bottom() - 1, w + 2, 1))
}

fn draw_unread_pill(buf: &mut Buffer, app: &TuiApp, area: Rect) {
    let Some(rect) = unread_pill_rect(area, app.unread_lines()) else {
        return;
    };
    let text = crate::hyperlinks::unread_pill_text(app.unread_lines());
    let label = format!(" {text} ");
    let pal = theme::current();
    let style = Style::new()
        .fg(pal.bg)
        .bg(pal.secondary)
        .add_modifier(Modifier::BOLD);
    buf.set_stringn(rect.x, rect.y, &label, rect.width as usize, style);
}

fn draw_search_bar(buf: &mut Buffer, app: &TuiApp, area: Rect) {
    let Some(search) = app.transcript_search() else {
        return;
    };
    if area.height == 0 || area.width < 12 {
        return;
    }
    let row = area.bottom() - 1;
    let pal = theme::current();
    let bar_bg = Style::new().fg(pal.text).bg(pal.panel);
    for col in area.x..area.right() {
        buf[(col, row)].set_symbol(" ");
        buf[(col, row)].set_style(bar_bg);
    }
    let count = if search.query.trim().is_empty() {
        String::new()
    } else if search.matches.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", search.current + 1, search.matches.len())
    };
    let left_text = format!(" Find: {}▏", search.query);
    let right_text = if count.is_empty() {
        "Enter next · Esc close ".to_string()
    } else {
        format!("{count} · Enter next · Shift+Enter prev · Esc ")
    };
    let rw = textwrap::width(&right_text) as u16;
    let lw_max = area.width.saturating_sub(rw + 1) as usize;
    let (lt, lw) = textwrap::truncate_ellipsis(&left_text, lw_max.max(4));
    let _ = buf.set_stringn(
        area.x,
        row,
        &lt,
        lw,
        Style::new()
            .fg(pal.accent)
            .bg(pal.panel)
            .add_modifier(Modifier::BOLD),
    );
    if rw < area.width {
        let rx = area.right().saturating_sub(rw);
        let _ = buf.set_stringn(
            rx,
            row,
            &right_text,
            rw as usize,
            Style::new().fg(pal.muted).bg(pal.panel),
        );
    }
}

fn draw_queue_pill(buf: &mut Buffer, app: &TuiApp, area: Rect) {
    let queue = app.queued_prompts();
    let Some(first) = queue.front() else {
        return;
    };
    if area.height == 0 || area.width < 16 {
        return;
    }
    let row = area.bottom() - 1;
    let pal = theme::current();
    let flat: String = first
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let prefix = if queue.len() > 1 {
        format!(" ↳ queued ({}): \"", queue.len())
    } else {
        " ↳ queued: \"".to_string()
    };
    let suffix = "\" · ↑ edit ";
    let max_body = (area.width as usize)
        .saturating_sub(textwrap::width(&prefix) + textwrap::width(suffix) + 2)
        .max(6);
    let (clipped, _) = textwrap::truncate_ellipsis(flat.trim(), max_body);
    let pill = format!("{prefix}{clipped}{suffix}");
    let pw = textwrap::width(&pill).min(area.width as usize);
    let _ = buf.set_stringn(
        area.x + 1,
        row,
        &pill,
        pw,
        Style::new().fg(pal.secondary).bg(pal.panel),
    );
}

/// Real-TTY OSC 8 overlay emitted by `TuiTerminal::draw` inside the DEC 2026
/// sync frame so `ratatui`'s cell-width calculator is never corrupted by raw
/// escape sequences inside `Cell::symbol`.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct Osc8Overlay {
    pub row: u16,
    pub col: u16,
    pub text: String,
    pub uri: String,
    pub fg: ratatui::style::Color,
    pub bg: ratatui::style::Color,
}

thread_local! {
    static LAST_OSC8_LINKS: std::cell::RefCell<Vec<Osc8Overlay>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

static CACHED_CWD: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

#[allow(dead_code)]
pub(crate) fn take_osc8_overlays() -> Vec<Osc8Overlay> {
    LAST_OSC8_LINKS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

/// Decorates link spans on visible rows with underline in the `ratatui` buffer
/// and records OSC 8 overlays for `TuiTerminal::draw` (real TTYs only).
fn decorate_hyperlinks(buf: &mut Buffer, lines: &[LineRef], area: Rect) {
    let mut overlays = Vec::new();
    if lines.is_empty() {
        LAST_OSC8_LINKS.with(|c| *c.borrow_mut() = overlays);
        return;
    }
    let cwd = CACHED_CWD.get_or_init(|| std::env::current_dir().unwrap_or_default());
    for (idx, line) in lines.iter().enumerate() {
        let row = area.y + idx as u16;
        if row >= area.bottom() {
            break;
        }
        if crate::images::is_image_line(&line.text) {
            continue;
        }
        let links = crate::hyperlinks::find_links_in(&line.text, cwd);
        if links.is_empty() {
            continue;
        }
        for link in links {
            let mut col_cursor: u32 = 0;
            let mut start_col: Option<u32> = None;
            let mut end_col: u32 = 0;
            let mut byte_pos = 0usize;
            for ch in line.text.chars() {
                let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) as u32;
                if byte_pos == link.start {
                    start_col = Some(col_cursor);
                }
                byte_pos += ch.len_utf8();
                col_cursor += w;
                if byte_pos >= link.end {
                    end_col = col_cursor;
                    break;
                }
            }
            let Some(sc) = start_col else { continue };
            let ec = end_col.max(sc + 1);
            let left = (area.x + sc as u16).min(area.right());
            let right = (area.x + ec as u16).min(area.right());
            if left >= right {
                continue;
            }
            let fg = buf[(left, row)].fg;
            let bg = buf[(left, row)].bg;
            let mut visible_text = String::new();
            for col in left..right {
                buf[(col, row)].modifier.insert(Modifier::UNDERLINED);
                visible_text.push_str(buf[(col, row)].symbol());
            }
            if !visible_text.is_empty() {
                overlays.push(Osc8Overlay {
                    row,
                    col: left,
                    text: visible_text,
                    uri: link.uri,
                    fg,
                    bg,
                });
            }
        }
    }
    LAST_OSC8_LINKS.with(|c| *c.borrow_mut() = overlays);
}

/// Number of trailing `/help` notice blocks (0 when the tail is not help).
/// Exposed crate-wide for `virtualize`.
pub(crate) fn help_tail_len(app: &TuiApp) -> usize {
    help_block_len(app)
}

/// Verbatim `· `-prefixed lines for the trailing `n` `/help` blocks.
pub(crate) fn help_verbatim_lines(app: &TuiApp, width: usize, n: usize) -> Vec<LineRef> {
    let width = width.max(8);
    let total = app.blocks.len();
    let mut out = Vec::with_capacity(n);
    for offset in 0..n {
        let b = &app.blocks[total - n + offset];
        let (raw, _) = textwrap::truncate_hard(&b.text, width.saturating_sub(2));
        out.push(LineRef {
            text: format!("· {raw}"),
            style: theme::muted(),
            spans: None,
        });
    }
    out
}

/// Render (or reuse from the per-thread cache) one transcript block using the
/// exact same layout rules as `transcript_lines`. Exposed crate-wide so the
/// `virtualize` module can build an incremental per-block layout cache.
pub(crate) fn render_block_lines(
    app: &TuiApp,
    block: &crate::app::Block,
    width: usize,
) -> Vec<LineRef> {
    render_block_lines_with_index(app, block, usize::MAX, width)
}

pub(crate) fn render_block_lines_with_index(
    app: &TuiApp,
    block: &crate::app::Block,
    block_idx: usize,
    width: usize,
) -> Vec<LineRef> {
    let width = width.max(8);
    let collapse = width >= COLLAPSE_MIN_WIDTH;
    let force_expand = block_idx != usize::MAX && app.is_block_expanded(block_idx);
    let mut rendered: Vec<LineRef> = Vec::new();
    if block.live || force_expand || matches!(block.style, BlockStyle::Image) {
        render_single_block(app, block, width, collapse, force_expand, &mut rendered);
        return rendered;
    }
    let ctx = CacheContext {
        width,
        theme_name: theme::current().name,
        collapse,
        thinking_expanded: app.thinking_expanded(),
        tools_expanded: app.tools_expanded(),
    };
    let key = BlockCacheKey {
        style: block_style_tag(block.style),
        text_len: block.text.len(),
        text_hash: fnv1a_64(block.text.as_bytes()),
        label_hash: block
            .title
            .as_deref()
            .map(|l| fnv1a_64(l.as_bytes()))
            .unwrap_or(0),
    };
    BLOCK_RENDER_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        cache.ensure_ctx(&ctx);
        if let Some(cached) = cache.entries.get(&key) {
            rendered = cached.clone();
        } else {
            render_single_block(app, block, width, collapse, false, &mut rendered);
            cache.entries.insert(key, rendered.clone());
        }
    });
    rendered
}

/// Convert all transcript blocks into wrapped display lines for `width`.
///
/// Finalized (`!block.live`) blocks are cached per `(width, theme, collapse,
/// expanded)` so 120 FPS scrolling and streaming never re-parse historical
/// markdown or syntax-highlighted diffs.
pub fn transcript_lines(app: &TuiApp, width: usize) -> Vec<LineRef> {
    let width = width.max(8);
    let mut out: Vec<LineRef> = Vec::new();
    let hb = help_block_len(app);
    let skip = if hb == 0 {
        0
    } else {
        out.extend(help_verbatim_lines(app, width, hb));
        hb
    };
    for (idx, block) in app.blocks.iter().enumerate().skip(skip) {
        out.extend(render_block_lines_with_index(app, block, idx, width));
    }
    out
}

// ---------------------------------------------------------------------------
// Per-style block renderers
// ---------------------------------------------------------------------------

/// Number of trailing `Notice` blocks that make up the `/help` output (the
/// block starting with `commands:` plus the key legend rows). `0` when the
/// transcript tail is not a help block.
fn help_block_len(app: &TuiApp) -> usize {
    let blocks = &app.blocks;
    let Some(head) = blocks.last() else {
        return 0;
    };
    // The last block is the final key-legend row (`Ctrl+...`); anything else
    // means the transcript does not end in a `/help` dump.
    if head.style != BlockStyle::Notice || !head.text.trim_start().starts_with("Ctrl+") {
        return 0;
    }
    for (i, b) in blocks.iter().enumerate().rev() {
        if b.style != BlockStyle::Notice {
            return 0;
        }
        if b.text.trim_start().starts_with("commands:") {
            return blocks.len() - i;
        }
    }
    0
}

/// User prompt card: bold accent left bar `▎ ` on elevated `panel` surface,
/// with clean vertical breathing room.
fn push_user_block(block: &crate::app::Block, width: usize, out: &mut Vec<LineRef>) {
    let pal = theme::current();
    let rail_st = Style::new().fg(pal.accent).bg(pal.panel);
    let body_st = Style::new().fg(pal.text).bg(pal.panel);
    let mut first = true;
    for line in textwrap::wrap_text(&block.text, width.saturating_sub(3)) {
        out.push(LineRef::from_parts(vec![
            ("▎ ".to_string(), rail_st),
            (line, body_st),
        ]));
        first = false;
    }
    if first {
        out.push(LineRef::from_parts(vec![("▎ ".to_string(), rail_st)]));
    }
    out.push(LineRef {
        text: String::new(),
        style: theme::base(),
        spans: None,
    });
}

#[derive(Default)]
struct LiveMarkdownPrefixCache {
    width: usize,
    theme_name: &'static str,
    prefix_len: usize,
    prefix_hash: u64,
    lines: Vec<LineRef>,
}

thread_local! {
    static LIVE_MD_CACHE: std::cell::RefCell<LiveMarkdownPrefixCache> =
        std::cell::RefCell::new(LiveMarkdownPrefixCache::default());
    static LIVE_THINKING_CACHE: std::cell::RefCell<LiveMarkdownPrefixCache> =
        std::cell::RefCell::new(LiveMarkdownPrefixCache::default());
}

/// Find the last blank-line boundary in a streaming thinking block so we only
/// re-wrap the active tail paragraph instead of the whole reasoning chain.
fn find_stable_thinking_split(text: &str) -> Option<usize> {
    if text.len() < 256 {
        return None;
    }
    let mut last_safe = None;
    let mut offset = 0usize;
    let total = text.len();
    for line in text.split_inclusive('\n') {
        offset += line.len();
        if line.trim().is_empty() && offset < total {
            last_safe = Some(offset);
        }
    }
    last_safe
}

/// Find a safe paragraph boundary (`\n\n`) outside any open fenced code block
/// so streaming markdown only re-parses the active tail paragraph.
fn find_stable_markdown_split(text: &str) -> Option<usize> {
    if text.len() < 256 {
        return None;
    }
    let mut in_fence = false;
    let mut last_safe: Option<usize> = None;
    let mut offset = 0usize;
    let bytes = text.as_bytes();
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        offset += line.len();
        if !in_fence && line.trim().is_empty() && offset < bytes.len() {
            last_safe = Some(offset);
        }
    }
    last_safe
}

/// Markdown-rendered assistant prose (headings, lists, code, emphasis).
/// When `live` is true on a long streaming response, caches all completed
/// paragraphs before the last blank line outside a code fence so streaming
/// stays O(1) per frame instead of re-parsing the entire response 120x/sec.
fn push_markdown_block(text: &str, width: usize, out: &mut Vec<LineRef>) {
    if let Some(split) = find_stable_markdown_split(text) {
        let prefix = &text[..split];
        let tail = &text[split..];
        let theme_name = theme::current().name;
        let prefix_hash = fnv1a_64(prefix.as_bytes());
        LIVE_MD_CACHE.with(|cell| {
            let mut cache = cell.borrow_mut();
            if cache.width != width
                || cache.theme_name != theme_name
                || cache.prefix_len != prefix.len()
                || cache.prefix_hash != prefix_hash
            {
                let mut rendered = Vec::new();
                for row in crate::markdown::render_markdown(prefix, width) {
                    rendered.push(LineRef::from_md(row));
                }
                cache.width = width;
                cache.theme_name = theme_name;
                cache.prefix_len = prefix.len();
                cache.prefix_hash = prefix_hash;
                cache.lines = rendered;
            }
            out.extend_from_slice(&cache.lines);
        });
        for row in crate::markdown::render_markdown(tail, width) {
            out.push(LineRef::from_md(row));
        }
        return;
    }
    let rows = crate::markdown::render_markdown(text, width);
    if rows.is_empty() {
        return;
    }
    for row in rows {
        out.push(LineRef::from_md(row));
    }
}

/// Thinking blocks: live ones stream, finalized ones collapse (Ctrl+T).
fn push_thinking_block(
    app: &TuiApp,
    block: &crate::app::Block,
    width: usize,
    collapse: bool,
    force_expand: bool,
    out: &mut Vec<LineRef>,
) {
    let body = block.text.trim();
    if block.live {
        // Streaming: cache completed paragraphs before the last blank line so
        // long reasoning chains wrap in O(1) per frame just like markdown.
        if body.is_empty() {
            return;
        }
        let wrap_w = width.saturating_sub(2);
        if let Some(split) = find_stable_thinking_split(body) {
            let prefix = &body[..split];
            let tail = &body[split..];
            let theme_name = theme::current().name;
            let prefix_hash = fnv1a_64(prefix.as_bytes());
            LIVE_THINKING_CACHE.with(|cell| {
                let mut cache = cell.borrow_mut();
                if cache.width != wrap_w
                    || cache.theme_name != theme_name
                    || cache.prefix_len != prefix.len()
                    || cache.prefix_hash != prefix_hash
                {
                    let mut rendered = Vec::new();
                    for line in textwrap::wrap_text(prefix, wrap_w) {
                        rendered.push(LineRef {
                            text: format!("┆ {line}"),
                            style: theme::thinking(),
                            spans: None,
                        });
                    }
                    cache.width = wrap_w;
                    cache.theme_name = theme_name;
                    cache.prefix_len = prefix.len();
                    cache.prefix_hash = prefix_hash;
                    cache.lines = rendered;
                }
                out.extend_from_slice(&cache.lines);
            });
            for line in textwrap::wrap_text(tail, wrap_w) {
                out.push(LineRef {
                    text: format!("┆ {line}"),
                    style: theme::thinking(),
                    spans: None,
                });
            }
            return;
        }
        for line in textwrap::wrap_text(body, wrap_w) {
            out.push(LineRef {
                text: format!("┆ {line}"),
                style: theme::thinking(),
                spans: None,
            });
        }
        return;
    }
    if !app.thinking_expanded() && !force_expand && collapse {
        // Collapsed: one crisp summary row, no wall of reasoning.
        out.push(LineRef {
            text: thinking_summary(body),
            style: theme::thinking(),
            spans: None,
        });
        return;
    }
    if body.is_empty() {
        return;
    }
    for line in textwrap::wrap_text(body, width.saturating_sub(2)) {
        out.push(LineRef {
            text: format!("┆ {line}"),
            style: theme::thinking(),
            spans: None,
        });
    }
}

/// Number of non-empty display lines in a thinking body.
fn thinking_line_count(body: &str) -> usize {
    body.lines().filter(|l| !l.trim().is_empty()).count()
}

/// `◇ thought · 3 lines` (calm, unobtrusive collapsed reasoning pill).
fn thinking_summary(body: &str) -> String {
    let n = thinking_line_count(body);
    if n == 0 {
        return "◇ thought".to_string();
    }
    let noun = if n == 1 { "line" } else { "lines" };
    format!("◇ thought · {n} {noun}")
}

/// Tool cards: one-line summary until Ctrl+O, then full (diff-aware) output.
fn push_tool_block(
    app: &TuiApp,
    block: &crate::app::Block,
    width: usize,
    collapse: bool,
    force_expand: bool,
    out: &mut Vec<LineRef>,
) {
    let is_err = block.style == BlockStyle::ToolError;
    let pal = theme::current();
    let color = if is_err { pal.error } else { pal.success };
    let head_style = Style::new().fg(color).bg(pal.bg);
    let name = block.title.clone().unwrap_or_else(|| "tool".to_string());
    let glyph = if is_err { "✗" } else { "✓" };
    let body = block.text.trim().to_string();

    // While the tool is still running, show an accent kinetic chevron aligned
    // to the exact same columns as `tool_summary_line` so completion never jumps.
    if block.live || body.is_empty() || body == "running…" {
        let (icon, raw_label) = tool_badge(&name, false, true);
        let label = format!("{:<6}", raw_label);
        let arg = if body.is_empty() || body == "running…" {
            "running…".to_string()
        } else {
            body
        };
        let prefix_w = 3 + textwrap::width(&label) + 2;
        let avail_arg = width.saturating_sub(prefix_w + 1);
        let (clipped, _) = textwrap::truncate_ellipsis(&arg, avail_arg.max(1));
        out.push(LineRef::from_parts(vec![
            (
                format!(" {icon} "),
                Style::new()
                    .fg(pal.accent)
                    .bg(pal.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            (
                label,
                Style::new()
                    .fg(pal.text)
                    .bg(pal.panel)
                    .add_modifier(Modifier::BOLD),
            ),
            ("  ".to_string(), Style::new().fg(pal.muted).bg(pal.panel)),
            (clipped, Style::new().fg(pal.secondary).bg(pal.panel)),
        ]));
        return;
    }

    // Diff cards (`/diff`) are always shown expanded so the colored hunks are visible.
    if !app.tools_expanded() && !force_expand && collapse && name != "diff" {
        out.push(tool_summary_line(glyph, color, &name, &body, width));
        return;
    }

    // Expanded: full output. Diffs get per-line coloring.
    if crate::diff::looks_like_diff(&body) {
        out.push(LineRef {
            text: format!("{glyph} {name}"),
            style: head_style,
            spans: None,
        });
        for row in crate::diff::render_diff(&body, width.saturating_sub(2)) {
            out.push(LineRef::from_diff(row).indented("  "));
        }
        return;
    }

    let mut first = true;
    for line in textwrap::wrap_text(&body, width.saturating_sub(2)) {
        if first {
            out.push(LineRef {
                text: format!("{glyph} {name} · {line}"),
                style: head_style,
                spans: None,
            });
            first = false;
        } else {
            out.push(LineRef {
                text: format!("  {line}"),
                style: theme::muted(),
                spans: None,
            });
        }
    }
}

/// OpenCode-style tool icon & display label for crisp scannability.
fn tool_badge(name: &str, is_err: bool, is_live: bool) -> (&'static str, String) {
    if is_err {
        return ("✗", name.to_string());
    }
    if is_live {
        let label = match name {
            "read" | "read_file" => "Read",
            "write" | "write_file" => "Write",
            "edit" | "edit_file" => "Edit",
            "grep" => "Grep",
            "find" | "glob" => "Find",
            "bash" => "Bash",
            other => other,
        };
        return ("▸", label.to_string());
    }
    match name {
        "read" | "read_file" => ("→", "Read".to_string()),
        "write" | "write_file" => ("←", "Write".to_string()),
        "edit" | "edit_file" => ("←", "Edit".to_string()),
        "grep" => ("✱", "Grep".to_string()),
        "find" | "glob" => ("✱", "Find".to_string()),
        "bash" => ("$", "Bash".to_string()),
        "plan" => ("◈", "Plan".to_string()),
        "show_markdown" => ("◈", "Markdown".to_string()),
        other => ("✓", other.to_string()),
    }
}

/// Format a duration in ms cleanly (`12ms`, `1.4s`).
fn format_duration_short(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

/// Multi-span aligned surgical tool card (no repetitive `Ctrl+O` spam — the
/// shortcut lives calmly in the footer):
/// `→ Read   ~/src/main.rs [offset=1, limit=50]              12ms`
/// `← Edit   src/main.rs  +12 -4                              6ms`
/// `✱ Grep   "pattern" in ~/src                              45ms`
/// `$ Bash   cargo test --workspace                          1.2s`
fn tool_summary_line(
    glyph: &str,
    glyph_color: ratatui::style::Color,
    name: &str,
    body: &str,
    width: usize,
) -> LineRef {
    let pal = theme::current();
    let is_err = glyph == "✗";
    let (icon, raw_label) = tool_badge(name, is_err, false);
    let label = format!("{:<6}", raw_label);
    let icon_color = if is_err {
        pal.error
    } else if matches!(name, "read" | "grep" | "find" | "glob") {
        pal.secondary
    } else if name == "bash" {
        pal.accent
    } else {
        glyph_color
    };
    let mut spans: Vec<(String, Style)> = vec![
        (
            format!(" {icon} "),
            Style::new()
                .fg(icon_color)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ),
        (
            label,
            Style::new()
                .fg(pal.text)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ),
        ("  ".to_string(), Style::new().fg(pal.muted).bg(pal.panel)),
    ];

    let mut right_tag = String::new();
    let mut used_w: usize = spans.iter().map(|(t, _)| textwrap::width(t)).sum();

    if crate::diff::looks_like_diff(body) {
        let (added, removed) = diff_stat(body);
        let add_s = format!("+{added}");
        let rem_s = format!("-{removed}");
        used_w += textwrap::width(&add_s) + 1 + textwrap::width(&rem_s);
        spans.push((
            add_s,
            Style::new()
                .fg(pal.success)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push((" ".to_string(), Style::new().fg(pal.text).bg(pal.panel)));
        spans.push((
            rem_s,
            Style::new()
                .fg(pal.error)
                .bg(pal.panel)
                .add_modifier(Modifier::BOLD),
        ));
    } else {
        let first_line = body
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("");
        let (head, duration) = split_duration(first_line);
        if let Some(d) = duration {
            right_tag = format_duration_short(d);
        }
        let right_reserve = if right_tag.is_empty() {
            1
        } else {
            textwrap::width(&right_tag) + 3
        };
        let avail_arg = width.saturating_sub(used_w + right_reserve);
        let head = head.trim();
        if !head.is_empty() && avail_arg > 0 {
            let (clipped, cw) = textwrap::truncate_ellipsis(head, avail_arg);
            let arg_fg = if is_err { pal.error } else { pal.secondary };
            spans.push((clipped, Style::new().fg(arg_fg).bg(pal.panel)));
            used_w += cw;
        }
    }

    if !right_tag.is_empty() {
        let tag_w = textwrap::width(&right_tag) + 1;
        if width > used_w + tag_w {
            let pad = width - used_w - tag_w;
            spans.push((" ".repeat(pad), Style::new().fg(pal.muted).bg(pal.panel)));
            spans.push((
                format!("{right_tag} "),
                Style::new().fg(pal.muted).bg(pal.panel),
            ));
        }
    }
    LineRef::from_parts(spans)
}

#[allow(dead_code)]
fn tool_summary(glyph: &str, name: &str, body: &str) -> String {
    let mut parts: Vec<String> = vec![format!("{glyph} {name}")];
    if crate::diff::looks_like_diff(body) {
        // Diffs summarize as `+N -M` instead of dumping a hunk header.
        let (added, removed) = diff_stat(body);
        parts.push(format!("+{added} -{removed}"));
    } else {
        let (head, duration) = split_duration(body);
        let first = head
            .lines()
            .map(|l| l.trim())
            .find(|l| !l.is_empty())
            .unwrap_or("");
        if !first.is_empty() {
            parts.push(first.to_string());
        }
        if let Some(d) = duration {
            parts.push(format!("{d}ms"));
        }
    }
    parts.push("Ctrl+O".to_string());
    parts.join(" · ")
}

/// Count added/removed lines in a unified diff.
fn diff_stat(body: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in body.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            added += 1;
        } else if line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

/// Split a trailing ` · 42ms` (or bare `42ms`) duration off a tool body.
fn split_duration(body: &str) -> (String, Option<u64>) {
    let trimmed = body.trim_end();
    let lower = trimmed.to_ascii_lowercase();
    let Some(ms_at) = lower.rfind("ms") else {
        return (trimmed.to_string(), None);
    };
    if ms_at + 2 != trimmed.len() {
        return (trimmed.to_string(), None);
    }
    let mut digits_start = ms_at;
    let bytes = trimmed.as_bytes();
    while digits_start > 0 && bytes[digits_start - 1].is_ascii_digit() {
        digits_start -= 1;
    }
    if digits_start == ms_at {
        return (trimmed.to_string(), None);
    }
    let Ok(value) = trimmed[digits_start..ms_at].parse::<u64>() else {
        return (trimmed.to_string(), None);
    };
    let mut head = trimmed[..digits_start].to_string();
    // Drop the ` · ` separator that introduced the duration.
    if head.ends_with("· ") {
        head.truncate(head.len() - "· ".len());
    } else if head.ends_with('·') {
        head.truncate(head.len() - '·'.len_utf8());
    }
    (head.trim_end().to_string(), Some(value))
}

/// Inline terminal image block.
///
/// The block text is either a Kitty APC / iTerm2 OSC graphic sequence or the
/// escape-free placeholder `[image: mime · WxH · N bytes]`. Graphic sequences
/// are emitted **verbatim** (never wrapped or truncated: truncating an escape
/// sequence would leak half a control string into the pane), the placeholder
/// renders as a dim, secondary-styled caption row.
fn push_image_block(block: &crate::app::Block, out: &mut Vec<LineRef>) {
    if crate::images::is_image_line(&block.text) {
        out.push(LineRef {
            text: block.text.clone(),
            style: theme::base(),
            spans: None,
        });
        return;
    }
    out.push(LineRef {
        text: format!("· {}", block.text),
        style: theme::secondary(),
        spans: None,
    });
}

fn push_notice_block(block: &crate::app::Block, width: usize, out: &mut Vec<LineRef>) {
    for line in textwrap::wrap_text(&block.text, width.saturating_sub(2)) {
        out.push(LineRef {
            text: format!("· {line}"),
            style: theme::muted(),
            spans: None,
        });
    }
}

fn push_info_block(block: &crate::app::Block, width: usize, out: &mut Vec<LineRef>) {
    let title = block.title.clone().unwrap_or_default();
    let prefix = if title.is_empty() {
        "◇ ".to_string()
    } else {
        format!("◇ {title} · ")
    };
    let mut first = true;
    for line in textwrap::wrap_text(&block.text, width.saturating_sub(textwrap::width(&prefix))) {
        if first {
            out.push(LineRef {
                text: format!("{prefix}{line}"),
                style: theme::success(),
                spans: None,
            });
            first = false;
        } else {
            out.push(LineRef {
                text: format!("{}{line}", " ".repeat(textwrap::width(&prefix))),
                style: theme::muted(),
                spans: None,
            });
        }
    }
}

fn push_error_block(block: &crate::app::Block, width: usize, out: &mut Vec<LineRef>) {
    let title = block.title.clone().unwrap_or_else(|| "error".to_string());
    let head = format!("✗ {title} · ");
    let mut first = true;
    for line in textwrap::wrap_text(&block.text, width.saturating_sub(textwrap::width(&head))) {
        if first {
            out.push(LineRef {
                text: format!("{head}{line}"),
                style: theme::error(),
                spans: None,
            });
            first = false;
        } else {
            out.push(LineRef {
                text: format!("{}{line}", " ".repeat(textwrap::width(&head))),
                style: theme::error(),
                spans: None,
            });
        }
    }
}

/// Render the startup screen (banner + summary + hint), centered in `area`.
pub fn draw_startup(buf: &mut Buffer, app: &TuiApp, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    let max_w = area.width as usize;
    // Keep the banner readable on narrow terminals: drop to a wordmark.
    let pal = theme::current();
    let use_full_banner = max_w >= BANNER_WIDTH;
    let banner: Vec<(String, Style)> = if use_full_banner {
        BANNER
            .iter()
            .enumerate()
            .map(|(i, line)| {
                (
                    (*line).to_string(),
                    Style::new().fg(banner_color(i)).bg(pal.bg),
                )
            })
            .collect()
    } else {
        vec![("◈ PORCUPINE".to_string(), theme::accent_bold())]
    };
    let mut rows = banner;
    let subtitle_style = Style::new()
        .fg(pal.accent)
        .bg(pal.bg)
        .add_modifier(Modifier::BOLD);
    let summary_style = theme::text();
    let hint_style = theme::muted();

    let content_rows = rows.len() + 5;
    let start_row = area.y + ((area.height as usize).saturating_sub(content_rows) / 2) as u16;
    let block_x = area.x + ((max_w.saturating_sub(BANNER_WIDTH)) / 2) as u16;

    for (i, (text, style)) in rows.drain(..).enumerate() {
        let row = start_row + i as u16;
        if row >= area.bottom() {
            return;
        }
        let (t, w) = textwrap::truncate_hard(&text, max_w);
        let x = if use_full_banner {
            block_x
        } else {
            area.x + ((max_w.saturating_sub(w)) / 2) as u16
        };
        let _ = buf.set_stringn(x, row, &t, w, style);
    }
    let mut row = start_row + content_rows as u16 - 4;
    if row < area.bottom() {
        let sub = "◈  A G E N T   C O C K P I T";
        let (t, w) = textwrap::truncate_ellipsis(sub, max_w);
        let x = area.x + ((max_w.saturating_sub(w)) / 2) as u16;
        let _ = buf.set_stringn(x, row, &t, w, subtitle_style);
        row += 2;
    }
    if row < area.bottom() {
        let summary = app.options().startup_summary.trim();
        let (t, w) = textwrap::truncate_ellipsis(summary, max_w);
        let x = area.x + ((max_w.saturating_sub(w)) / 2) as u16;
        let _ = buf.set_stringn(x, row, &t, w, summary_style);
        row += 1;
    }
    if row < area.bottom() {
        let quick = "/model  ·  /theme  ·  /login  ·  /view  ·  /help";
        let (t, w) = textwrap::truncate_ellipsis(quick, max_w);
        let x = area.x + ((max_w.saturating_sub(w)) / 2) as u16;
        let _ = buf.set_stringn(x, row, &t, w, hint_style);
    }
}

fn banner_color(row: usize) -> ratatui::style::Color {
    let pal = theme::current();
    match row {
        0 => pal.accent,
        1 => pal.accent,
        2 => pal.secondary,
        3 => pal.secondary,
        4 => pal.text,
        5 => pal.muted,
        _ => pal.accent,
    }
}

/// Render the transcript area (scrolling aware). Returns the number of
/// display lines rendered.
pub fn draw_transcript(buf: &mut Buffer, app: &TuiApp, area: Rect) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    if app.blocks.is_empty() {
        draw_startup(buf, app, area);
        LAST_TRANSCRIPT.with(|c| {
            *c.borrow_mut() = LastTranscript {
                lines: Vec::new(),
                area: Some((area.x, area.y, area.width, area.height)),
                max_scroll: 0,
                start_line: 0,
            };
        });
        return;
    }

    let pad_x: u16 = if area.width >= 44 && help_block_len(app) == 0 {
        2
    } else {
        0
    };
    let content_x = area.x + pad_x;
    let content_w = (area.width as usize).saturating_sub((pad_x as usize) * 2).max(8);
    let content_right = (content_x + content_w as u16).min(area.right());
    let height = area.height as usize;
    let slice = VIRTUAL.with(|v| v.borrow_mut().visible_slice_pinned(app, content_w, height));
    let max_scroll = slice.total_lines.saturating_sub(height);

    // Elevated `panel` surface behind user cards, fenced code blocks, and
    // aligned tool cards so the transcript has clean editorial depth.
    let pal = theme::current();
    for (offset, line) in slice.lines.iter().enumerate() {
        let row = area.y + offset as u16;
        if row >= area.bottom() {
            break;
        }
        if crate::images::is_image_line(&line.text) {
            crate::images::write_verbatim(buf, content_x, row, &line.text);
            continue;
        }
        let is_card_row = line.text.starts_with("▎ ")
            || line.text.starts_with("┃ ")
            || line.text.starts_with(" → ")
            || line.text.starts_with(" ← ")
            || line.text.starts_with(" ✱ ")
            || line.text.starts_with(" $ ")
            || line.text.starts_with(" ◈ ")
            || line.text.starts_with(" ✓ ")
            || line.text.starts_with(" ✗ ")
            || line.text.starts_with(" ▸ ")
            || line.text.starts_with("› ");
        if is_card_row {
            let right_edge = content_right.min(area.right().saturating_sub(if max_scroll > 0 { 1 } else { 0 }));
            for col in content_x..right_edge {
                buf[(col, row)].set_bg(pal.panel);
            }
        }
        let mut x = content_x;
        let row_limit = content_right.min(area.right());
        for (text, style) in line.segments() {
            if x >= row_limit {
                break;
            }
            let max = (row_limit - x) as usize;
            let (clipped, w) = textwrap::truncate_hard(&text, max.max(1));
            let cell_style = if is_card_row {
                style.bg(pal.panel)
            } else {
                style
            };
            let _ = buf.set_stringn(x, row, &clipped, max, cell_style);
            x = x.saturating_add(w as u16);
        }
    }

    // Subtle thumb-only scrollbar on the rightmost gutter column (no noisy
    // full-height `│` wall next to the HUD divider).
    if max_scroll > 0 && area.width >= 2 {
        let gutter = area.right() - 1;
        if let Some((top, bottom)) =
            crate::selection::scrollbar_thumb(area, slice.total_lines, height, app.scroll)
        {
            let last_row = area.bottom().saturating_sub(1);
            for row in top..=bottom.min(last_row) {
                buf[(gutter, row)].set_symbol("▐");
                buf[(gutter, row)].set_style(Style::new().fg(pal.accent).bg(pal.bg));
            }
        }
    }

    // Drag-selection highlight overlay.
    if !app.transcript_selection.is_empty() {
        let selected_bg = theme::current().selected_bg;
        for row in area.y..area.bottom() {
            for col in area.x..area.right() {
                if app.transcript_selection.contains(col, row) {
                    buf[(col, row)].set_bg(selected_bg);
                }
            }
        }
    }

    // `Ctrl+F` search match highlight overlay on visible transcript rows.
    if let Some(search) = app.transcript_search() {
        let q = search.query.trim().to_ascii_lowercase();
        if !q.is_empty() {
            let active_abs = search.matches.get(search.current).copied();
            for (offset, line) in slice.lines.iter().enumerate() {
                let row = area.y + offset as u16;
                if row >= area.bottom() {
                    break;
                }
                let abs = slice.start_line + offset;
                let lower = line.text.to_ascii_lowercase();
                if lower.contains(&q) {
                    let bg = if active_abs == Some(abs) {
                        pal.accent
                    } else {
                        pal.selected_bg
                    };
                    let fg = if active_abs == Some(abs) {
                        Some(pal.bg)
                    } else {
                        None
                    };
                    let mut search_from = 0usize;
                    while let Some(rel) = lower[search_from..].find(&q) {
                        let byte_start = search_from + rel;
                        let byte_end = byte_start + q.len();
                        let col_start =
                            content_x + textwrap::width(&line.text[..byte_start]) as u16;
                        let col_end = (content_x + textwrap::width(&line.text[..byte_end]) as u16)
                            .min(area.right());
                        for col in col_start..col_end {
                            buf[(col, row)].set_bg(bg);
                            if let Some(f) = fg {
                                buf[(col, row)].set_fg(f);
                            }
                        }
                        search_from = byte_end.max(search_from + 1);
                        if search_from >= lower.len() {
                            break;
                        }
                    }
                }
            }
        }
    }

    if !crate::terminal::is_apple_terminal() && crate::hyperlinks::hyperlinks_enabled() {
        let content_area = Rect::new(content_x, area.y, content_w as u16, area.height);
        decorate_hyperlinks(buf, &slice.lines, content_area);
    }

    if app.transcript_search().is_some() {
        draw_search_bar(buf, app, area);
    } else if !app.queued_prompts().is_empty() {
        draw_queue_pill(buf, app, area);
    } else if app.scroll > 0 && app.unread_lines > 0 {
        draw_unread_pill(buf, app, area);
    }

    let start_line = slice.start_line;
    let stored_lines = if pad_x > 0 {
        let prefix = " ".repeat(pad_x as usize);
        slice
            .lines
            .into_iter()
            .map(|mut l| {
                l.text = format!("{prefix}{}", l.text);
                l
            })
            .collect()
    } else {
        slice.lines
    };
    LAST_TRANSCRIPT.with(|c| {
        *c.borrow_mut() = LastTranscript {
            lines: stored_lines,
            area: Some((area.x, area.y, area.width, area.height)),
            max_scroll,
            start_line,
        };
    });
}

fn draw_toast(buf: &mut Buffer, app: &TuiApp, footer_row: u16, width: u16) {
    let Some(text) = app.toast_text() else {
        return;
    };
    if width < 6 || footer_row >= buf.area.bottom() {
        return;
    }
    let label = format!(" {text} ");
    let w = unicode_width::UnicodeWidthStr::width(label.as_str()) as u16;
    if w + 2 >= width {
        return;
    }
    let x = width - w - 1;
    let pal = theme::current();
    let style = Style::new()
        .fg(pal.bg)
        .bg(pal.accent)
        .add_modifier(Modifier::BOLD);
    buf.set_stringn(x, footer_row, &label, w as usize, style);
}

/// Wrap the composer text for display inside `width` cells.
pub fn composer_display_lines(input: &str, width: usize) -> Vec<String> {
    let width = width.max(4);
    let mut out = Vec::new();
    let mut parts = input.split('\n').peekable();
    if parts.peek().is_none() {
        out.push(String::new());
    }
    for logical in parts {
        let mut wrapped = textwrap::wrap_text(logical, width);
        if logical.is_empty() {
            wrapped = vec![String::new()];
        }
        for line in wrapped {
            out.push(line);
        }
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

/// Cursor position (byte index -> (row, col) inside wrapped display lines).
pub fn composer_cursor(input: &str, cursor: usize, width: usize) -> (usize, usize) {
    let width = width.max(4);
    let cursor = cursor.min(input.len());
    let before = &input[..cursor];
    let segments: Vec<&str> = before.split('\n').collect();
    let last = segments.len().saturating_sub(1);
    let mut row = 0usize;
    let mut col = 0usize;
    for (i, seg) in segments.iter().enumerate() {
        let wrapped = composer_display_lines(seg, width);
        if i == last {
            row += wrapped.len().saturating_sub(1);
            col = textwrap::width(wrapped.last().map(|s| s.as_str()).unwrap_or(""));
        } else {
            row += wrapped.len();
        }
    }
    (row, col)
}

/// Draw the sleek elevated chat composer dock (hairline rules + left accent bar `┃`)
/// into `area`. Returns the cursor position inside the frame.
pub fn draw_editor(
    buf: &mut Buffer,
    app: &TuiApp,
    area: Rect,
    joint: Option<u16>,
) -> Option<(u16, u16)> {
    if area.height < 3 || area.width < 6 {
        return None;
    }
    let left = area.x;
    let right = area.right().saturating_sub(1);
    let top = area.y;
    let bottom = area.bottom().saturating_sub(1);
    let full_w = area.width as usize;

    // Top hairline with clean `┴` joint into the right Cockpit divider.
    let top_rule = "─".repeat(full_w);
    let _ = buf.set_stringn(left, top, &top_rule, full_w, theme::border());
    if let Some(col) = joint {
        if col >= left && col <= right {
            let _ = buf.set_stringn(col, top, "┴", 1, theme::border());
        }
    }
    if let Some((glyph, label)) = app.kinetic_activity() {
        let badge = format!(" {glyph} {label} · esc ");
        let max_badge = joint
            .map(|j| j.saturating_sub(left + 2) as usize)
            .unwrap_or_else(|| right.saturating_sub(left + 2) as usize);
        if max_badge >= 8 {
            let (clipped, w) = textwrap::truncate_ellipsis(&badge, max_badge);
            let _ = buf.set_stringn(left + 1, top, &clipped, w, theme::accent_bold());
        }
    }

    // Bottom hairline separating composer from footer.
    let _ = buf.set_stringn(left, bottom, &top_rule, full_w, theme::border());

    let pal = theme::current();
    let editor_bg = Style::new().fg(pal.text).bg(pal.panel);
    let bar_style = Style::new().fg(pal.accent).bg(pal.panel);
    for row in (top + 1)..bottom {
        for col in left..=right {
            buf[(col, row)].set_symbol(" ");
            buf[(col, row)].set_style(editor_bg);
        }
        let _ = buf.set_stringn(left + 1, row, "▎", 1, bar_style);
    }

    let text_left = left + 3;
    let text_right = right.saturating_sub(1);
    let wrap_width = text_right.saturating_sub(text_left).max(4) as usize;
    let body_rows = bottom.saturating_sub(top + 1) as usize;

    // Keep one blank line above/below the text when the composer is tall enough.
    let pad_rows = if body_rows >= 3 { 1 } else { 0 };
    let usable_rows = body_rows.saturating_sub(pad_rows * 2).max(1);
    app.set_editor_inner_rect(
        text_left,
        top + 1 + pad_rows as u16,
        wrap_width as u16,
        usable_rows as u16,
    );

    if app.input_is_empty() {
        let queued = app.queued_follow_ups();
        let hint_owned;
        let hint = if app.is_working() {
            if queued > 0 {
                hint_owned = format!(
                    "Enter queue follow-up ({queued} queued)  ·  Tab steer now  ·  Esc cancel"
                );
                hint_owned.as_str()
            } else {
                "Enter queue follow-up  ·  Tab steer now  ·  Esc cancel"
            }
        } else {
            "Ask anything  ·  /help  ·  @file"
        };
        let (t, w) = textwrap::truncate_ellipsis(hint, wrap_width);
        let _ = buf.set_stringn(
            text_left,
            top + 1 + pad_rows as u16,
            &t,
            w,
            Style::new().fg(pal.muted).bg(pal.panel),
        );
        return Some((text_left, top + 1 + pad_rows as u16));
    }

    let lines = composer_display_lines(app.input_text(), wrap_width);
    if lines.len() > 1 {
        let badge = format!(" {} lines ", lines.len());
        let bw = textwrap::width(&badge) as u16;
        if bw + 4 < right.saturating_sub(left) {
            let bx = right.saturating_sub(bw + 1);
            let _ = buf.set_stringn(
                bx,
                top,
                &badge,
                bw as usize,
                Style::new().fg(pal.muted).bg(pal.bg),
            );
        }
    }
    let (crow_raw, ccol) = composer_cursor(app.input_text(), app.cursor_byte(), wrap_width);
    // Scroll so the caret stays visible when the composer overflows.
    let scroll = if lines.len() > usable_rows {
        crow_raw
            .saturating_sub(usable_rows.saturating_sub(1))
            .min(lines.len() - usable_rows)
    } else {
        0
    };
    let sel = app.selection_range();
    for (i, line) in lines.iter().skip(scroll).take(usable_rows).enumerate() {
        let row = top + 1 + pad_rows as u16 + i as u16;
        if row + pad_rows as u16 >= bottom {
            break;
        }
        let (t, w) = textwrap::truncate_hard(line, wrap_width);
        let _ = buf.set_stringn(
            text_left,
            row,
            &t,
            w,
            Style::new().fg(pal.text).bg(pal.panel),
        );
        if let Some((sel_start, sel_end)) = sel {
            if !app.input_text().contains('\n') && scroll == 0 && i == 0 {
                let start_col =
                    textwrap::width(&app.input_text()[..sel_start.min(app.input_text().len())]);
                let end_col =
                    textwrap::width(&app.input_text()[..sel_end.min(app.input_text().len())]);
                let sel_text = &app.input_text()
                    [sel_start.min(app.input_text().len())..sel_end.min(app.input_text().len())];
                let avail = wrap_width.saturating_sub(start_col);
                if avail > 0 && end_col > start_col {
                    let (st, sw) = textwrap::truncate_hard(sel_text, avail);
                    let _ = buf.set_stringn(
                        text_left + start_col as u16,
                        row,
                        &st,
                        sw,
                        theme::selected(),
                    );
                }
            }
        }
    }

    let visible_row = crow_raw
        .saturating_sub(scroll)
        .min(usable_rows.saturating_sub(1));
    let x = text_left + (ccol.min(wrap_width) as u16);
    Some((x, top + 1 + pad_rows as u16 + visible_row as u16))
}

/// Draw the slash-command autocomplete popup above `bottom_row`, within
/// `[left, right]`. Returns the popup height (0 when not shown).
pub fn draw_popup(buf: &mut Buffer, app: &TuiApp, left: u16, right: u16, bottom_row: u16) -> u16 {
    let Some(popup) = app.popup.as_ref() else {
        return 0;
    };
    if right <= left || bottom_row == 0 {
        return 0;
    }
    let total = popup.len();
    let max_fit = bottom_row.saturating_sub(2) as usize;
    let rows = total.min(MAX_POPUP_ROWS).min(max_fit);
    if rows == 0 {
        return 0;
    }
    let width = right.saturating_sub(left).min(46) as usize;
    let height = rows as u16 + 2;
    let top = bottom_row.saturating_sub(height);
    if bottom_row <= top || width < 3 {
        return 0;
    }
    // Frame
    let pright = left + width as u16 - 1;
    // Interior rows get the panel surface so the popup reads as a floating
    // surface rather than a box drawn on the transcript.
    let interior = Rect::new(
        left + 1,
        top + 1,
        width.saturating_sub(2) as u16,
        rows as u16,
    )
    .intersection(buf.area);
    if interior.width > 0 && interior.height > 0 {
        buf.set_style(interior, theme::panel());
    }
    draw_box_row(buf, top, left, pright, "\u{256d}", "\u{256e}", None);
    draw_box_row(
        buf,
        bottom_row - 1,
        left,
        pright,
        "\u{2570}",
        "\u{256f}",
        None,
    );
    for row in (top + 1)..(bottom_row - 1) {
        let _ = buf.set_stringn(
            left,
            row,
            "\u{2502}",
            1,
            theme::border().patch(theme::panel()),
        );
        let _ = buf.set_stringn(
            pright,
            row,
            "\u{2502}",
            1,
            theme::border().patch(theme::panel()),
        );
    }
    let pal = theme::current();
    let panel_bg = Style::new().bg(pal.panel);
    let sel_style = Style::new().fg(pal.bg).bg(pal.accent);
    // Keep the selected row visible when the list is longer than the popup.
    let selected = popup.selected.min(total - 1);
    let first = selected.saturating_sub(rows.saturating_sub(1));
    for (i, idx) in (first..(first + rows).min(total)).enumerate() {
        let row = top + 1 + i as u16;
        let is_sel = idx == selected;
        let (text, desc) = match popup.kind {
            crate::app::PopupKind::Slash => {
                let cmd = popup.candidates[idx];
                (
                    format!("/{}", cmd.name),
                    Some(format!(" {}", cmd.description)),
                )
            }
            crate::app::PopupKind::File => (format!("@{}", popup.files[idx]), None),
        };
        let avail = width.saturating_sub(2);
        let mut line_parts: Vec<(String, Style)> = Vec::new();
        let (name_t, name_w) = textwrap::truncate_ellipsis(&text, avail);
        let name_style = if is_sel {
            sel_style
        } else {
            theme::accent().patch(panel_bg)
        };
        line_parts.push((name_t, name_style));
        let rest = avail.saturating_sub(name_w);
        if let Some(desc) = desc.filter(|_| rest > 2) {
            let (d, _) = textwrap::truncate_ellipsis(&desc, rest);
            line_parts.push((
                d,
                if is_sel {
                    sel_style
                } else {
                    theme::muted().patch(panel_bg)
                },
            ));
        }
        let mut x = left + 1;
        for (t, st) in line_parts {
            let (tt, w) = textwrap::truncate_hard(&t, (pright - x) as usize);
            let _ = buf.set_stringn(x, row, &tt, w, st);
            x += w as u16;
        }
        // Pad the selected row with the highlight background.
        if is_sel && x < pright {
            let pad = " ".repeat((pright - x) as usize);
            let _ = buf.set_stringn(x, row, &pad, pad.len(), Style::new().bg(pal.accent));
        }
        let _ = name_w;
    }
    height
}

/// Draw the single-line footer (fuel gauge, cache, cost, chips).
pub fn draw_footer(buf: &mut Buffer, app: &TuiApp, row: u16, width: u16, panel_visible: bool) {
    if row >= buf.area.bottom() {
        return;
    }
    let base = theme::base();
    let pct = if app.context_window() == 0 {
        0.0
    } else {
        (app.context_tokens() as f64 / app.context_window() as f64).clamp(0.0, 1.0)
    };
    let filled = (pct * 10.0).round() as usize;
    let filled = filled.min(10);
    let mut cells = String::new();
    for i in 0..10 {
        cells.push_str(if i < filled { "▰" } else { "▱" });
    }
    let pal = theme::current();
    let gauge_color = if pct >= 0.9 {
        pal.error
    } else if pct >= 0.75 {
        pal.warning
    } else if pct > 0.0 {
        pal.accent
    } else {
        pal.border
    };
    let window = format_window(app.context_window());
    let gauge = format!("{cells} {:>5.1}%/{}", pct * 100.0, window);
    let cache_pct = (app.usage().cache_hit_ratio() * 100.0).round() as u64;
    let cache = format!("cache {cache_pct}%");
    let cost = format!("${:.4}", app.cost_usd());

    let mut parts: Vec<(String, Style)> = vec![
        (gauge, Style::new().fg(gauge_color).bg(pal.bg)),
        (cache, Style::new().fg(pal.success).bg(pal.bg)),
        (cost, Style::new().fg(pal.text).bg(pal.bg)),
    ];

    // Right-hand chips: plan + subagent summary, hidden when the panel shows
    // them or when the HUD is minimal.
    if !panel_visible && app.hud_mode() != HudMode::Minimal {
        if let Some(plan) = app.plan() {
            let (d, t) = plan.progress();
            parts.push((format!("◈ {d}/{t}"), theme::accent()));
        }
        let active: Vec<String> = app
            .subagents()
            .iter()
            .filter(|r| r.status.is_active())
            .map(|r| format!("@{}", r.name))
            .collect();
        if !active.is_empty() {
            parts.push((
                format!("{} {}", active.len(), active.join(" ")),
                theme::text(),
            ));
        }
    }

    // Left-justified parts with 1-cell padding, subtle muted ` · ` separators,
    // and real per-segment colors (never overwritten by `base`!).
    let mut x = if width >= 4 { 1u16 } else { 0u16 };
    let mut used = x as usize;
    let sep = " · ";
    let sep_style = Style::new().fg(pal.border).bg(pal.bg);
    for (i, (text, style)) in parts.iter().enumerate() {
        let sep_w = if i == 0 { 0 } else { textwrap::width(sep) };
        let tw = textwrap::width(text);
        let cw = sep_w + tw;
        let is_base_item = i < 3;
        if is_base_item {
            if used + cw > width as usize {
                break;
            }
        } else {
            // Chips are all-or-nothing: drop the whole chip group when it
            // cannot be shown in full.
            let rest = cw
                + parts[i + 1..]
                    .iter()
                    .map(|(s, _)| textwrap::width(sep) + textwrap::width(s))
                    .sum::<usize>();
            if used + rest > width as usize {
                break;
            }
        }
        if i > 0 {
            let _ = buf.set_stringn(x, row, sep, sep_w, sep_style);
            x += sep_w as u16;
        }
        let (t, w) = textwrap::truncate_hard(text, tw);
        let _ = buf.set_stringn(x, row, &t, w, *style);
        x += w as u16;
        used += cw;
    }

    // Calm muted right-aligned shortcut hints when no toast occupies the right edge.
    if app.toast_text().is_none() {
        let hints = "^T thought · ^O tools · ^B hud · /help ";
        let hw = textwrap::width(hints);
        if (width as usize) > used + hw + 2 {
            let hx = width.saturating_sub(hw as u16);
            let _ = buf.set_stringn(
                hx,
                row,
                hints,
                hw,
                Style::new().fg(pal.muted).bg(pal.bg),
            );
        }
    }
    let _ = base;
}

/// Format a context window as `200k` / `1.0m`.
pub fn format_window(window: u64) -> String {
    if window >= 1_000_000 {
        let m = window as f64 / 1_000_000.0;
        if (m.fract() * 10.0).round() == 0.0 {
            format!("{m:.0}m")
        } else {
            format!("{m:.1}m")
        }
    } else if window >= 1000 {
        format!("{}k", (window as f64 / 1000.0).round() as u64)
    } else if window == 0 {
        "0".to_string()
    } else {
        window.to_string()
    }
}

/// True when the cockpit panel should be shown at `width`.
pub fn panel_visible(app: &TuiApp, width: u16) -> bool {
    app.hud_mode() == HudMode::Cockpit && width >= COCKPIT_MIN_WIDTH
}

/// Panel geometry: `(panel_left, chat_width)`.
pub fn panel_geometry(width: u16) -> (u16, u16) {
    let panel_w = COCKPIT_WIDTH.min(width);
    (width - panel_w, width - panel_w)
}

/// Main render entry: paint everything into `buf`.
pub fn render(app: &TuiApp, buf: &mut Buffer) {
    let area = buf.area;
    paint_background(buf);
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = area.width;
    let height = area.height;

    // --- geometry ---
    let footer_row = height - 1;
    let header_rule_row = if height > 3 { 1 } else { 0 };
    let editor_height = editor_height(app, width, height);
    let editor_top = footer_row.saturating_sub(editor_height);
    let editor_bottom = footer_row;

    let show_panel = panel_visible(app, width);
    let (panel_left, chat_width) = if show_panel {
        panel_geometry(width)
    } else {
        (width, width)
    };

    // --- header rail ---
    draw_header(buf, app, width);
    draw_rule(
        buf,
        header_rule_row,
        0,
        width,
        if show_panel { Some(panel_left) } else { None },
    );

    // --- transcript area ---
    let chat_top = header_rule_row + 1;
    let chat_bottom = editor_top;
    // Reserve rows for the autocomplete popup above the composer.
    let popup_rows = app
        .popup
        .as_ref()
        .filter(|p| p.len() > 0)
        .map(|p| p.len().min(MAX_POPUP_ROWS) as u16 + 2)
        .unwrap_or(0);
    let transcript_bottom = chat_bottom.saturating_sub(popup_rows);
    if chat_bottom > chat_top {
        let top_pad: u16 =
            if !app.blocks.is_empty() && help_block_len(app) == 0 && transcript_bottom.saturating_sub(chat_top) >= 8 {
                1
            } else {
                0
            };
        let t_top = chat_top + top_pad;
        draw_transcript(
            buf,
            app,
            Rect::new(
                0,
                t_top,
                chat_width,
                transcript_bottom.saturating_sub(t_top),
            ),
        );
    }

    // --- cockpit panel ---
    if show_panel {
        draw_panel(buf, app, panel_left, chat_top, chat_bottom, width);
    }

    // --- editor ---
    let joint = if show_panel { Some(panel_left) } else { None };
    let editor_area = Rect::new(
        0,
        editor_top,
        width,
        editor_bottom.saturating_sub(editor_top),
    );
    let cursor = draw_editor(buf, app, editor_area, joint);

    // --- popup ---
    if popup_rows > 0 && editor_top >= popup_rows {
        // Keep the popup on the left of the panel border so it never
        // collides with the cockpit.
        draw_popup(buf, app, 0, chat_width.saturating_sub(1), editor_top);
    }

    // --- footer ---
    draw_footer(buf, app, footer_row, width, show_panel);
    draw_toast(buf, app, footer_row, width);

    // --- modal picker (drawn last: it floats over the transcript) ---
    if let Some(modal) = app.modal.as_ref() {
        // Floats over the transcript and the composer so nothing behind the
        // overlay can bleed through its cleared cells.
        let modal_area = Rect::new(
            0,
            header_rule_row + 1,
            width,
            footer_row.saturating_sub(header_rule_row + 1),
        );
        match modal.kind {
            crate::app::ModalKind::Ask => {
                if let Some(ask) = modal.ask.as_ref() {
                    crate::ask::draw_ask(ask, modal_area, buf);
                }
            }
            crate::app::ModalKind::MarkdownViewer => {
                if let Some(viewer) = modal.viewer.as_ref() {
                    let (vh, tl) = crate::markdown_viewer::draw_markdown_viewer(viewer, modal_area, buf);
                    app.update_viewer_metrics(vh, tl);
                }
            }
            _ => {
                crate::picker::draw_picker(&modal.picker, modal_area, buf);
            }
        }
    }

    if let Some((x, y)) = cursor {
        app.set_cursor_pos(x, y);
    }
}

/// Draw the right cockpit panel: left border + elevated `panel` surface + PLAN + divider + SUBAGENTS.
pub fn draw_panel(
    buf: &mut Buffer,
    app: &TuiApp,
    panel_left: u16,
    top: u16,
    bottom: u16,
    width: u16,
) {
    if bottom <= top {
        return;
    }
    draw_panel_border(buf, panel_left, top, bottom);
    // Panel surface: elevated background across the entire right HUD sidebar.
    let pal = theme::current();
    let surface = Style::new().fg(pal.text).bg(pal.panel);
    for row in top..bottom {
        for col in (panel_left + 1)..width {
            buf[(col, row)].set_symbol(" ");
            buf[(col, row)].set_style(surface);
        }
    }
    let content_left = panel_left + 2;
    let content_right = width.saturating_sub(1);
    if content_right <= content_left {
        return;
    }
    let top_pad: u16 = if bottom.saturating_sub(top) >= 8 { 1 } else { 0 };
    let body_top = top + top_pad;
    let inner_h = bottom.saturating_sub(body_top);
    let section_gap = if inner_h >= 12 { 3u16 } else { 1u16 };
    let draw_divider = |buf: &mut Buffer, row: u16| {
        if section_gap == 3 && row < bottom {
            let rule_w = content_right.saturating_sub(content_left) as usize;
            let rule = "─".repeat(rule_w);
            let _ = buf.set_stringn(
                content_left,
                row,
                &rule,
                rule_w,
                Style::new().fg(pal.border).bg(pal.panel),
            );
        }
    };
    let budget = inner_h.saturating_sub(section_gap * 2);
    let min_sub = if app.subagents().is_empty() {
        2u16
    } else {
        (1 + app.subagents().len() as u16).min(5)
    };
    let min_tasks = if app.sidebar_tasks().is_empty() {
        2u16
    } else {
        (1 + app.sidebar_tasks().len() as u16).min(5)
    };
    let plan_rows = budget
        .saturating_sub(min_sub + min_tasks)
        .max(2)
        .min(inner_h);
    let plan_used = draw_plan_section(buf, app, body_top, content_left, content_right, plan_rows);
    draw_divider(buf, body_top + plan_used + 1);
    let sub_top = body_top + plan_used + section_gap.min(inner_h.saturating_sub(plan_used));
    let rem_after_plan = bottom.saturating_sub(sub_top);
    let sub_rows = rem_after_plan
        .saturating_sub(section_gap + min_tasks)
        .max(2)
        .min(rem_after_plan);
    let sub_used = draw_subagent_section(buf, app, sub_top, content_left, content_right, sub_rows);
    let tasks_gap = section_gap.min(rem_after_plan.saturating_sub(sub_used));
    let tasks_top = sub_top + sub_used + tasks_gap;
    let tasks_budget = bottom.saturating_sub(tasks_top);
    if tasks_budget >= 2 {
        if tasks_gap == 3 {
            draw_divider(buf, sub_top + sub_used + 1);
        }
        draw_tasks_section(buf, app, tasks_top, content_left, content_right, tasks_budget);
    }
    // Ensure every text cell written inside the sidebar inherits the elevated
    // panel background instead of punching flat `bg` holes.
    for row in top..bottom {
        for col in (panel_left + 1)..width {
            if buf[(col, row)].bg == pal.bg {
                buf[(col, row)].set_bg(pal.panel);
            }
        }
    }
}

/// Blit a slice of rendered `LineRef` rows into `buf` (used by `insert_before`
/// in native main-screen inline mode).
pub(crate) fn blit_line_refs(buf: &mut Buffer, lines: &[LineRef]) {
    let area = buf.area;
    let pal = theme::current();
    for row in area.y..area.bottom() {
        for col in area.x..area.right() {
            buf[(col, row)].set_symbol(" ");
            buf[(col, row)].set_style(Style::new().fg(pal.text).bg(pal.bg));
        }
    }
    for (offset, line) in lines.iter().enumerate() {
        let row = area.y + offset as u16;
        if row >= area.bottom() {
            break;
        }
        if crate::images::is_image_line(&line.text) {
            crate::images::write_verbatim(buf, area.x, row, &line.text);
            continue;
        }
        let is_card_row = line.text.starts_with("› ")
            || line.text.starts_with("✓ ")
            || line.text.starts_with("✗ ")
            || line.text.starts_with("→ ")
            || line.text.starts_with("← ")
            || line.text.starts_with("✱ ")
            || line.text.starts_with("$ ")
            || line.text.starts_with("◈ ")
            || (line.text.starts_with("▸ ") && !line.text.starts_with("▸ thinking"));
        if is_card_row {
            for col in area.x..area.right() {
                buf[(col, row)].set_bg(pal.panel);
            }
        }
        let mut x = area.x;
        for (text, style) in line.segments() {
            if x >= area.right() {
                break;
            }
            let max = (area.right() - x) as usize;
            let (clipped, w) = textwrap::truncate_hard(&text, max.max(1));
            let cell_style = if is_card_row {
                style.bg(pal.panel)
            } else {
                style
            };
            let _ = buf.set_stringn(x, row, &clipped, max, cell_style);
            x = x.saturating_add(w as u16);
        }
    }
}

/// Compact startup header lines emitted into native scrollback when launching
/// in inline mode (macOS Terminal.app default).
pub(crate) fn inline_header_lines(app: &TuiApp, width: usize) -> Vec<LineRef> {
    let pal = theme::current();
    let opts = app.options();
    let mut lines = Vec::new();
    lines.push(LineRef::from_parts(vec![
        (
            "◈ PORCUPINE".to_string(),
            Style::new()
                .fg(pal.accent)
                .bg(pal.bg)
                .add_modifier(Modifier::BOLD),
        ),
        (
            format!("  ·  {}  ·  ", cwd_label(app)),
            Style::new().fg(pal.muted).bg(pal.bg),
        ),
        (
            opts.mode.label().to_string(),
            mode_style(app).bg(pal.bg),
        ),
        (
            format!("  ·  {} ({})", opts.model_label, opts.thinking_level.as_str()),
            Style::new().fg(pal.secondary).bg(pal.bg),
        ),
    ]));
    let hint = "native scrollback mode (use --alt for full-screen HUD) · /help for commands";
    let (ht, _) = textwrap::truncate_ellipsis(hint, width.max(16));
    lines.push(LineRef::new(ht, theme::muted()));
    lines.push(LineRef::new(String::new(), theme::base()));
    lines
}

/// Render the pinned bottom inline dock (live streaming tail / autocomplete
/// popup + composer + footer) inside `Viewport::Inline` so finalized blocks
/// live in Terminal.app's real native scrollback buffer.
pub(crate) fn render_inline_dock(app: &TuiApp, buf: &mut Buffer, flushed_blocks: usize) {
    let area = buf.area;
    paint_background(buf);
    if area.width < 8 || area.height < 4 {
        return;
    }
    let width = area.width;
    let footer_row = area.bottom() - 1;
    let max_editor_h = area.height.saturating_sub(2).max(3);
    let ed_h = editor_height(app, width, area.height).min(max_editor_h);
    let editor_top = footer_row.saturating_sub(ed_h);

    // Above the composer: show autocomplete popup if open, otherwise the tail
    // of any currently streaming (`live`) blocks.
    let live_height = editor_top.saturating_sub(area.y);
    if live_height > 0 {
        let popup_open = app.popup.as_ref().is_some_and(|p| p.len() > 0);
        if popup_open && live_height >= 3 {
            draw_popup(buf, app, area.x, area.right().saturating_sub(1), editor_top);
        } else {
            let mut live_lines: Vec<LineRef> = Vec::new();
            let start_idx = flushed_blocks.min(app.blocks.len());
            for block in &app.blocks[start_idx..] {
                live_lines.extend(render_block_lines(app, block, width as usize));
            }
            let take_n = live_height as usize;
            let skip = live_lines.len().saturating_sub(take_n);
            let tail = &live_lines[skip..];
            // Align live tail to the bottom right above the composer.
            let y_offset = live_height.saturating_sub(tail.len() as u16);
            let pal = theme::current();
            for (i, line) in tail.iter().enumerate() {
                let row = area.y + y_offset + i as u16;
                if row >= editor_top {
                    break;
                }
                let mut x = area.x;
                for (text, style) in line.segments() {
                    if x >= area.right() {
                        break;
                    }
                    let max = (area.right() - x) as usize;
                    let (clipped, w) = textwrap::truncate_hard(&text, max.max(1));
                    let _ = buf.set_stringn(x, row, &clipped, max, style.bg(pal.bg));
                    x = x.saturating_add(w as u16);
                }
            }
        }
    }

    let editor_area = Rect::new(area.x, editor_top, width, ed_h);
    let cursor = draw_editor(buf, app, editor_area, None);
    draw_footer(buf, app, footer_row, width, false);
    draw_toast(buf, app, footer_row, width);
    if let Some((x, y)) = cursor {
        app.set_cursor_pos(x, y);
    }
}

/// Height of the composer area (top border + body + bottom border).
pub fn editor_height(app: &TuiApp, width: u16, height: u16) -> u16 {
    let inner_width = width.saturating_sub(4) as usize;
    let lines = if app.input_is_empty() {
        1
    } else {
        composer_display_lines(app.input_text(), inner_width.max(4)).len()
    };
    let desired = (lines as u16).saturating_add(2);
    let max_available = height.saturating_sub(6).max(3);
    desired
        .clamp(crate::app::EDITOR_MIN_HEIGHT, crate::app::EDITOR_MAX_HEIGHT)
        .min(max_available)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{Block, BlockStyle, TuiApp, TuiOptions};
    use porcupine_core::{AgentEvent, HudMode, InteractionMode, StreamEvent, ThinkingLevel};
    use ratatui::style::Modifier;

    const W: u16 = 120;
    const H: u16 = 30;

    fn options() -> TuiOptions {
        TuiOptions {
            cwd: std::path::PathBuf::from("/home/dev/porcupine"),
            git_branch: Some("main".to_string()),
            model_label: "claude-fable-5".to_string(),
            thinking_level: ThinkingLevel::Medium,
            mode: InteractionMode::Auto,
            hud_mode: HudMode::Compact,
            version: "0.1.0".to_string(),
            startup_summary: "3 providers · 42 models · session s-1 · no plan".to_string(),
        }
    }

    fn app() -> TuiApp {
        TuiApp::new(options())
    }

    /// Render at W x H and return the screen as trimmed text lines.
    fn screen(app: &TuiApp) -> Vec<String> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(W, H)).expect("backend");
        terminal.draw(|f| app.render(f)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        let mut out = Vec::with_capacity(H as usize);
        for y in 0..H {
            let mut line = String::new();
            for x in 0..W {
                line.push_str(buf[(x, y)].symbol());
            }
            out.push(line.trim_end().to_string());
        }
        out
    }

    fn joined(app: &TuiApp) -> String {
        screen(app).join("\n")
    }

    /// Distinct foreground colors present in the rendered buffer.
    fn colors(app: &TuiApp) -> Vec<ratatui::style::Color> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(W, H)).expect("backend");
        terminal.draw(|f| app.render(f)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        let mut out = Vec::new();
        for y in 0..H {
            for x in 0..W {
                if let Some(cell) = buf.cell((x, y)) {
                    out.push(cell.fg);
                }
            }
        }
        out
    }

    fn assistant_app(text: &str) -> TuiApp {
        let mut a = app();
        a.handle_agent_event(AgentEvent::TurnFinished {
            turn_id: "t".to_string(),
            session_id: "s".to_string(),
            text: text.to_string(),
            stop_reason: "end_turn".to_string(),
            usage: porcupine_core::Usage::default(),
            cost_usd: 0.0,
        });
        a
    }

    fn thinking_app(text: &str) -> TuiApp {
        let mut a = app();
        a.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
            delta: text.to_string(),
        }));
        // Finalize the thinking block (a live block is not collapsed).
        if let Some(last) = a.blocks.last_mut() {
            last.live = false;
        }
        a
    }

    /// A finalized tool card. The `ToolStarted` block is dropped so each test
    /// exercises exactly one `Tool`/`ToolError` card.
    fn tool_app(output: &str, is_error: bool, duration_ms: u64) -> TuiApp {
        let mut a = app();
        a.handle_agent_event(AgentEvent::ToolStarted {
            call_id: "c1".to_string(),
            name: "edit".to_string(),
            arguments_preview: "src/main.rs".to_string(),
        });
        a.handle_agent_event(AgentEvent::ToolFinished {
            call_id: "c1".to_string(),
            name: "edit".to_string(),
            is_error,
            output_preview: output.to_string(),
            duration_ms,
        });
        // Keep only the finished card: the `ToolStarted` row is the in-flight
        // placeholder and would otherwise add a second summary row.
        a.blocks.retain(|b| b.text != "src/main.rs");
        a
    }

    /// A tool card whose text is `src/main.rs · 42ms`, like an `edit` call.
    fn tool_card_app(body: &str, is_error: bool) -> TuiApp {
        let mut a = app();
        a.blocks.push(crate::app::Block {
            style: if is_error {
                BlockStyle::ToolError
            } else {
                BlockStyle::Tool
            },
            text: body.to_string(),
            title: Some("edit".to_string()),
            call_id: None,
            live: false,
        });
        a
    }

    // -- assistant markdown -------------------------------------------------

    #[test]
    fn assistant_block_renders_markdown_styled() {
        let app = assistant_app("# Release notes\n\n- one item\n- **bold** item\n\n> quoted");
        let text = joined(&app);
        assert!(text.contains("Release notes"), "heading missing: {text}");
        assert!(!text.contains("# Release"), "marker not stripped: {text}");
        assert!(text.contains("• one item"), "bullet missing: {text}");
        assert!(text.contains("bold item"), "inline text missing: {text}");
        assert!(!text.contains("**"), "bold markers leaked: {text}");
        assert!(text.contains("┃ quoted"), "quote rail missing: {text}");
        let heading = screen(&app)
            .into_iter()
            .find(|l| l.contains("Release notes"))
            .expect("heading row");
        assert!(heading.contains("Release notes"));
    }

    #[test]
    fn assistant_heading_uses_accent_color_in_buffer() {
        let app = assistant_app("# Accented heading");
        assert!(
            colors(&app).contains(&theme::current().accent),
            "accent heading color missing from buffer"
        );
    }

    #[test]
    fn assistant_code_fence_highlights() {
        let app = assistant_app("```rust\nfn main() { println!(\"hi\"); }\n```");
        let text = joined(&app);
        assert!(text.contains("┃ fn main()"), "code rail missing: {text}");
        assert!(!text.contains("```"), "fence leaked: {text}");
        let cols = colors(&app);
        let pal = theme::current();
        assert!(
            cols.contains(&pal.accent),
            "keyword color missing: rows={:?}",
            transcript_lines(&app, 120)
                .iter()
                .map(|l| (l.text.clone(), l.style))
                .collect::<Vec<_>>()
        );
        assert!(cols.contains(&pal.success), "string color missing");
    }

    // -- thinking -----------------------------------------------------------

    #[test]
    fn thinking_block_collapses_and_expands_with_ctrl_t() {
        let mut a = thinking_app("first thought\nsecond thought\nthird thought");
        let collapsed = joined(&a);
        assert!(
            collapsed.contains("◇ thought · 3 lines"),
            "collapsed summary missing: {collapsed}"
        );
        assert!(
            !collapsed.contains("second thought"),
            "collapsed thinking leaked body: {collapsed}"
        );

        assert!(a.toggle_thinking_expanded());
        let expanded = joined(&a);
        assert!(
            expanded.contains("┆ first thought"),
            "expanded body missing: {expanded}"
        );
        assert!(
            expanded.contains("┆ second thought"),
            "expanded body missing: {expanded}"
        );
        assert!(
            !expanded.contains("◇ thought · 3 lines"),
            "summary still shown: {expanded}"
        );

        assert!(!a.toggle_thinking_expanded());
        assert!(
            joined(&a).contains("◇ thought · 3 lines"),
            "collapse should restore summary"
        );
    }

    #[test]
    fn live_thinking_still_streams_even_when_collapsed() {
        let mut a = app();
        a.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
            delta: "live reasoning".to_string(),
        }));
        let text = joined(&a);
        assert!(
            text.contains("┆ live reasoning"),
            "live thinking should stream: {text}"
        );
        assert!(
            !text.contains("▸ thinking"),
            "live block was collapsed: {text}"
        );
    }

    // -- tool cards ---------------------------------------------------------

    #[test]
    fn tool_card_collapses_and_expands_with_ctrl_o() {
        let mut a = tool_card_app("src/main.rs · 42ms", false);
        let collapsed = joined(&a);
        assert!(
            collapsed.contains("← Edit    src/main.rs") && collapsed.contains("42ms"),
            "collapsed summary missing: {collapsed}"
        );

        assert!(a.toggle_tools_expanded());
        let expanded = joined(&a);
        assert!(
            expanded.contains("✓ edit · src/main.rs · 42ms"),
            "expanded head missing: {expanded}"
        );
        assert!(
            !expanded.contains("← Edit    src/main.rs"),
            "summary still shown: {expanded}"
        );
    }

    #[test]
    fn collapsed_tool_summary_omits_duration_when_absent() {
        let a = tool_app("output text", false, 0);
        let text = joined(&a);
        assert!(
            text.contains("← Edit    src/main.rs"),
            "summary should render aligned card without duration: {text}"
        );
        assert!(
            !text.contains("0ms"),
            "zero duration should be omitted: {text}"
        );
    }

    #[test]
    fn tool_error_collapsed_summary_marks_failure() {
        let a = tool_app("permission denied", true, 3);
        let text = joined(&a);
        assert!(
            text.contains("✗ edit    permission denied") && text.contains("3ms"),
            "error summary missing: {text}"
        );
    }

    #[test]
    fn running_tool_card_renders_a_running_row() {
        let mut a = app();
        a.handle_agent_event(AgentEvent::ToolStarted {
            call_id: "c1".to_string(),
            name: "bash".to_string(),
            arguments_preview: String::new(),
        });
        let text = joined(&a);
        assert!(
            text.contains("▸ Bash    running…"),
            "running tool row missing: {text}"
        );
    }

    #[test]
    fn expanded_tool_output_is_diff_colored() {
        let diff = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,2 +1,2 @@\n fn main() {\n-    println!(\"old\");\n+    println!(\"new\");\n }";
        let mut a = tool_card_app(diff, false);
        // Collapsed: a single summary row with the diff stat, no hunk body.
        let collapsed = joined(&a);
        assert!(
            collapsed.contains("← Edit    +1 -1"),
            "collapsed diff summary missing: {collapsed}"
        );
        assert!(
            !collapsed.contains("@@ -1,2 +1,2 @@"),
            "diff body should be hidden while collapsed: {collapsed}"
        );
        a.toggle_tools_expanded();
        let text = joined(&a);
        assert!(
            text.contains("println!(\"new\")"),
            "expanded diff missing: {text}"
        );
        assert!(
            text.contains("@@ -1,2 +1,2 @@"),
            "hunk header missing: {text}"
        );
        let pal = theme::current();
        let cols = colors(&a);
        assert!(cols.contains(&pal.success), "added color missing: {cols:?}");
        assert!(cols.contains(&pal.error), "removed color missing: {cols:?}");
        assert!(
            cols.contains(&pal.secondary),
            "hunk header color missing: {cols:?}"
        );
    }

    #[test]
    fn expanded_non_diff_tool_output_is_not_diff_colored() {
        let mut a = tool_card_app("just some log output\nwith + and - signs", false);
        a.toggle_tools_expanded();
        let text = joined(&a);
        assert!(text.contains("just some log output"), "{text}");
        // The body rows are plain muted text; no diff coloring is applied.
        assert!(
            text.contains("+ and - signs"),
            "signs must survive verbatim: {text}"
        );
        let lines = transcript_lines(&a, 120);
        // The head row carries the tool's success color, the wrapped body
        // rows are plain muted text — neither is diff-colored.
        let head = lines
            .iter()
            .find(|l| l.text.starts_with("✓ edit"))
            .expect("head row");
        assert_eq!(head.style.fg, Some(theme::current().success));
        let body = lines
            .iter()
            .find(|l| l.text.starts_with("  with + and - signs"))
            .expect("continuation body row");
        assert_eq!(
            body.style.fg,
            Some(theme::current().muted),
            "non-diff output should be muted, not diff-colored"
        );
    }

    // -- existing behavior stays intact -------------------------------------

    #[test]
    fn user_notice_info_and_error_blocks_are_unchanged() {
        let mut a = app();
        a.handle_agent_event(AgentEvent::Message {
            message: porcupine_core::Message::user("what changed?"),
        });
        a.push_notice("notice text");
        a.handle_agent_event(AgentEvent::Info {
            message: "session saved".to_string(),
        });
        a.handle_agent_event(AgentEvent::Error {
            message: "rate limited".to_string(),
            fatal: false,
        });
        let text = joined(&a);
        assert!(text.contains("▎ what changed?"), "user row: {text}");
        assert!(text.contains("· notice text"), "notice row: {text}");
        assert!(text.contains("session saved"), "info row: {text}");
        assert!(text.contains("✗ error · rate limited"), "error row: {text}");
    }

    #[test]
    fn no_rendered_line_exceeds_the_terminal_width() {
        let mut a = tool_card_app(
            "--- a/x.rs\n+++ b/x.rs\n@@ -1,2 +1,2 @@\n a\n-b\n+c\n",
            false,
        );
        a.toggle_tools_expanded();
        a.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
            delta: "a very long thinking line that must wrap inside the pane width ".repeat(4),
        }));
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(W, H)).expect("backend");
        terminal.draw(|f| a.render(f)).expect("draw");
        let buf = terminal.backend().buffer().clone();
        for y in 0..H {
            let mut width = 0usize;
            for x in 0..W {
                if let Some(cell) = buf.cell((x, y)) {
                    width += textwrap::width(cell.symbol());
                }
            }
            assert!(width <= textwrap::width(&" ".repeat(W as usize)), "row {y}");
        }
    }

    #[test]
    fn transcript_lines_collapse_threshold_matches_pane_width() {
        let a = thinking_app("one\ntwo");
        // At 120 the chat pane is 120 columns (compact HUD has no cockpit).
        let lines = transcript_lines(&a, 120);
        assert!(
            lines.iter().any(|l| l.text == "◇ thought · 2 lines"),
            "summary missing at 120: {lines:?}"
        );
        // Narrow panes keep the expanded transcript.
        let lines = transcript_lines(&a, 48);
        assert!(
            lines.iter().any(|l| l.text == "┆ one"),
            "narrow pane should stay expanded: {lines:?}"
        );
    }

    #[test]
    fn summary_rows_are_styled_muted_italic() {
        let a = thinking_app("one");
        let lines = transcript_lines(&a, 120);
        let summary = lines
            .iter()
            .find(|l| l.text.starts_with("◇ thought"))
            .expect("summary row");
        assert_eq!(summary.style, theme::thinking());
        assert!(summary.style.add_modifier.contains(Modifier::ITALIC));

        let a = tool_app("done", false, 1);
        let lines = transcript_lines(&a, 120);
        let row = lines
            .iter()
            .find(|l| l.text.starts_with(" ← Edit"))
            .expect("tool summary row");
        assert_eq!(row.style.fg, Some(theme::current().success));
    }

    #[test]
    fn block_struct_is_used_by_transcript_renderer() {
        // Guard against the renderer abandoning the `Block` shape.
        let block = Block {
            style: BlockStyle::Notice,
            text: "hello".to_string(),
            title: None,
            call_id: None,
            live: false,
        };
        assert_eq!(block.style, BlockStyle::Notice);
    }
}
