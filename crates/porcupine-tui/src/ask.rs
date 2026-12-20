//! Interactive `ask_question` modal: rendering + key routing.
//!
//! The `ask_question` tool blocks the agent until the user answers. The host
//! CLI calls [`crate::TuiApp::open_ask_question`] with the tool-call id, the
//! question, the selectable options and whether a free-text answer is allowed.
//! Every key press is then routed to this modal (normal composer keys are
//! suppressed) until it emits exactly one
//! [`TuiIntent::AskQuestionAnswer`](crate::TuiIntent::AskQuestionAnswer).
//!
//! Key map:
//!
//! - `↑` / `↓` move the option cursor (wraps),
//! - `Enter` on an option answers with that option's text,
//! - typing a digit `1..=N` + `Enter` answers with option `N`,
//! - `Tab` switches between the option list and the free-text line,
//! - any printable character types into the free-text line (shown when the
//!   question allows free text or has no options),
//! - `Backspace` / `Delete` / `←` / `→` / `Home` / `End` edit that line,
//! - `Esc` cancels: emits an answer with an empty `answer`,
//! - paste inserts into the free-text line.
//!
//! Rendering clears every cell in the modal rectangle to the active theme's
//! panel background, so nothing behind the overlay bleeds through.

use crate::app::{AskModal, ModalKind, TuiApp, TuiIntent};
use crate::textwrap;
use crate::theme;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Style;

/// Widest the ask modal grows (clamped to the terminal).
const MAX_MODAL_WIDTH: u16 = 78;

impl TuiApp {
    /// Route one key press to the open `ask_question` modal, returning the
    /// single intent it may emit.
    pub(crate) fn handle_ask_key(&mut self, key: KeyEvent) -> Vec<TuiIntent> {
        let mut out = Vec::new();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let Some(modal) = self.modal.as_mut() else {
            return out;
        };
        let Some(ask) = modal.ask.as_mut() else {
            return out;
        };
        if modal.kind != ModalKind::Ask {
            return out;
        }
        match key.code {
            KeyCode::Esc => {
                let id = ask.id.clone();
                self.modal = None;
                out.push(TuiIntent::AskQuestionAnswer {
                    id,
                    answer: String::new(),
                });
            }
            KeyCode::Up => {
                ask.typing = false;
                if !ask.options.is_empty() {
                    ask.selected = if ask.selected == 0 {
                        ask.options.len() - 1
                    } else {
                        ask.selected - 1
                    };
                }
            }
            KeyCode::Down => {
                ask.typing = false;
                if !ask.options.is_empty() {
                    ask.selected = (ask.selected + 1) % ask.options.len();
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                if ask.allow_free_text {
                    ask.typing = !ask.typing;
                }
            }
            KeyCode::Enter => {
                let answer = ask.answer();
                if answer.is_empty() {
                    // Nothing to submit yet: keep the modal open and focus the
                    // free-text line so the next keystrokes land there.
                    if ask.allow_free_text {
                        ask.typing = true;
                    }
                    return out;
                }
                let id = ask.id.clone();
                self.modal = None;
                out.push(TuiIntent::AskQuestionAnswer { id, answer });
            }
            KeyCode::Left if ask.typing => ask.input.left(),
            KeyCode::Right if ask.typing => ask.input.right(),
            KeyCode::Home if ask.typing => ask.input.home(),
            KeyCode::End if ask.typing => ask.input.end(),
            KeyCode::Backspace => {
                if ask.typing {
                    ask.input.backspace();
                }
            }
            KeyCode::Delete => {
                if ask.typing {
                    ask.input.delete();
                }
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                // A digit picks an option when the free-text line is not
                // focused; anything else starts typing a custom answer (only
                // when free text is allowed or the question has no options).
                if !ask.typing && ask.allow_free_text {
                    ask.typing = true;
                    ask.input.text.clear();
                    ask.input.cursor = 0;
                }
                let numbered = c.is_ascii_digit() && !ask.options.is_empty();
                if ask.typing || numbered {
                    ask.typing = true;
                    ask.input.insert(c);
                }
            }
            _ => {}
        }
        out
    }

    /// Handle a bracketed paste while the ask modal is open.
    pub(crate) fn handle_ask_paste(&mut self, text: &str) {
        if let Some(modal) = self.modal.as_mut() {
            if let Some(ask) = modal.ask.as_mut() {
                ask.typing = true;
                ask.input.insert_str(text);
            }
        }
    }
}

impl AskModal {
    /// The answer `Enter` would submit right now: free text when the user has
    /// typed something, otherwise the highlighted option's text.
    pub fn answer(&self) -> String {
        let typed = self.input.text.trim();
        if self.typing || !typed.is_empty() {
            if !typed.is_empty() {
                // "2" + Enter selects option 2.
                if let Ok(n) = typed.parse::<usize>() {
                    if n >= 1 && n <= self.options.len() {
                        return self.options[n - 1].clone();
                    }
                }
                return typed.to_string();
            }
            if self.typing && !self.options.is_empty() {
                return self.options.get(self.selected).cloned().unwrap_or_default();
            }
            return String::new();
        }
        self.options.get(self.selected).cloned().unwrap_or_default()
    }

    /// The rectangle the modal occupies inside `area` (centered, clamped).
    pub fn rect(&self, area: Rect) -> Rect {
        if area.width < 10 || area.height < 6 {
            return Rect::new(area.x, area.y, area.width, area.height);
        }
        let width = MAX_MODAL_WIDTH.min(area.width.saturating_sub(4)).max(10);
        let inner = width.saturating_sub(6) as usize;
        // top border + question lines + blank + options + free-text line + hint
        let question_rows = textwrap::wrap_text(&self.question, inner.max(8))
            .len()
            .clamp(1, 4) as u16;
        let option_rows = self.options.len().clamp(1, 8) as u16;
        let rows = 3 + question_rows + option_rows + 2;
        let height = rows.min(area.height.saturating_sub(2)).max(6);
        let x = area.x + (area.width - width) / 2;
        let y = area.y + (area.height - height) / 2;
        Rect::new(x, y, width, height)
    }
}

/// Write `text` into `buf` at `(x, row)`, clipped to `max` cells and never
/// leaving a stale glyph behind.
fn put(buf: &mut Buffer, x: u16, row: u16, text: &str, max: usize, style: Style) -> u16 {
    if row < buf.area.y || row >= buf.area.bottom() || max == 0 {
        return 0;
    }
    let area = buf.area;
    let (clipped, w) = textwrap::truncate_hard(text, max);
    let mut cx = x;
    let mut used = 0usize;
    for ch in clipped.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + cw > max {
            break;
        }
        if cx >= area.right() {
            break;
        }
        if cx < area.left() {
            cx += cw as u16;
            used += cw;
            continue;
        }
        let cell = &mut buf[(cx, row)];
        cell.set_symbol(&ch.to_string());
        cell.set_style(style);
        if cw > 1 {
            for dx in 1..cw as u16 {
                if cx + dx < area.right() {
                    let cover = &mut buf[(cx + dx, row)];
                    cover.set_symbol(" ");
                    cover.set_style(style);
                }
            }
        }
        cx += cw.max(1) as u16;
        used += cw;
    }
    w.min(used) as u16
}

/// Draw the `ask_question` modal centered inside `area`.
pub fn draw_ask(ask: &AskModal, area: Rect, buf: &mut Buffer) -> Rect {
    let rect = ask.rect(area);
    if rect.width < 6 || rect.height < 4 {
        return rect;
    }
    let pal = theme::current();
    let panel_bg = Style::new().bg(pal.panel);
    let left = rect.x;
    let right = rect.x + rect.width - 1;
    let top = rect.y;
    let bottom = rect.y + rect.height - 1;

    // Opaque surface: clear every cell of the modal so background text never
    // bleeds through the overlay.
    let panel_style = theme::panel();
    for y in rect.y..(rect.y + rect.height) {
        for x in rect.x..(rect.x + rect.width) {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.reset();
                cell.set_symbol(" ");
                cell.set_style(panel_style);
            }
        }
    }

    let border = theme::border().patch(panel_bg);
    put(buf, left, top, "\u{256d}", 1, border);
    put(buf, right, top, "\u{256e}", 1, border);
    put(buf, left, bottom, "\u{2570}", 1, border);
    put(buf, right, bottom, "\u{256f}", 1, border);
    if right > left + 1 {
        let fill = "\u{2500}".repeat((right - left - 1) as usize);
        put(
            buf,
            left + 1,
            top,
            &fill,
            (right - left - 1) as usize,
            border,
        );
        put(
            buf,
            left + 1,
            bottom,
            &fill,
            (right - left - 1) as usize,
            border,
        );
    }
    for row in (top + 1)..bottom {
        put(buf, left, row, "\u{2502}", 1, border);
        put(buf, right, row, "\u{2502}", 1, border);
    }

    let (title, tw) = textwrap::truncate_hard(" Question ", (right - left - 2) as usize);
    if tw > 0 && tw < (right - left).saturating_sub(2) as usize {
        put(
            buf,
            left + 2,
            top,
            &title,
            tw,
            theme::accent_bold().patch(panel_bg),
        );
    }

    let inner_left = left + 2;
    let inner_right = right.saturating_sub(1);
    let inner_w = inner_right.saturating_sub(inner_left) as usize;
    if inner_w < 4 {
        return rect;
    }

    let mut row = top + 1;
    // Question text (wrapped, at most 4 rows).
    for line in textwrap::wrap_text(&ask.question, inner_w)
        .into_iter()
        .take(4)
    {
        if row >= bottom {
            return rect;
        }
        let (l, lw) = textwrap::truncate_ellipsis(&line, inner_w);
        put(buf, inner_left, row, &l, lw, theme::base().patch(panel_bg));
        row += 1;
    }
    if row < bottom {
        row += 1;
    }

    // Options, numbered 1..N with a selection cursor.
    let remaining_free_text = ask.allow_free_text && row + 1 < bottom;
    let option_budget =
        bottom.saturating_sub(row) as usize - if remaining_free_text { 2 } else { 1 };
    for (i, option) in ask.options.iter().enumerate() {
        if i >= option_budget.min(8) {
            break;
        }
        let is_sel = i == ask.selected && !ask.typing;
        let marker = if is_sel { "\u{25b8} " } else { "  " };
        let line = format!("{marker}{}. {}", i + 1, option);
        if is_sel {
            let fill = " ".repeat(inner_w);
            put(
                buf,
                inner_left,
                row,
                &fill,
                inner_w,
                Style::new().bg(pal.accent),
            );
        }
        let style = if is_sel {
            Style::new().fg(pal.bg).bg(pal.accent)
        } else {
            Style::new().fg(pal.text).bg(pal.panel)
        };
        let (l, lw) = textwrap::truncate_ellipsis(&line, inner_w);
        put(buf, inner_left, row, &l, lw, style);
        row += 1;
    }
    if ask.options.is_empty() {
        let hint = "type your answer below";
        let (l, lw) = textwrap::truncate_ellipsis(hint, inner_w);
        put(buf, inner_left, row, &l, lw, theme::muted().patch(panel_bg));
        row += 1;
    }

    // Free-text line.
    if ask.allow_free_text && row < bottom.saturating_sub(1) {
        row += 1;
        let cursor = if ask.typing { "\u{258f}" } else { "" };
        let shown = format!("\u{2039} {}{cursor}", ask.input.text);
        let (l, lw) = textwrap::truncate_hard(&shown, inner_w);
        let style = if ask.typing {
            theme::base().patch(panel_bg)
        } else {
            theme::muted().patch(panel_bg)
        };
        put(buf, inner_left, row, &l, lw, style);
    }

    // Hint on the bottom border, right-aligned.
    if rect.width > 26 {
        let hint = if ask.allow_free_text {
            " ↑/↓ move · Enter answer · Esc cancel "
        } else {
            " ↑/↓ move · Enter select · Esc cancel "
        };
        let max = (right - left).saturating_sub(3) as usize;
        let (h, hw) = textwrap::truncate_hard(hint, max);
        if hw > 0 && hw < max {
            put(
                buf,
                right - 1 - hw as u16,
                bottom,
                &h,
                hw,
                theme::muted().patch(panel_bg),
            );
        }
    }
    rect
}
