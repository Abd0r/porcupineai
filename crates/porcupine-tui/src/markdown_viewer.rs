//! Full-screen opaque scrollable markdown viewer overlay (mirrors TS
//! `packages/tui/src/components/markdown-viewer.ts`).
//!
//! Opened by both the agent-initiated `show_markdown` tool and `/view <file>`.
//! Keybindings: `q` / `Esc` close, `↑`/`↓`/`j`/`k` scroll, `PgUp`/`PgDn`/`Space`
//! page scroll, `Home`/`g` top, `End`/`G` bottom, plus mouse wheel scrolling.

use crate::{markdown, textwrap, theme};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use std::cell::RefCell;

#[derive(Default)]
struct ViewerRenderCache {
    width: usize,
    theme_name: &'static str,
    content_len: usize,
    content_hash: u64,
    lines: Vec<Vec<markdown::Span>>,
}

thread_local! {
    static VIEWER_CACHE: RefCell<ViewerRenderCache> = RefCell::new(ViewerRenderCache::default());
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// State of an open markdown viewer overlay.
#[derive(Debug, Clone)]
pub struct MarkdownViewerModal {
    pub title: String,
    pub path: Option<String>,
    pub content: String,
    pub scroll: usize,
    /// Last rendered content height (used for PgUp/PgDn and clamping).
    pub viewport_height: usize,
    /// Last total wrapped line count (used for clamping and scroll percentage).
    pub total_lines: usize,
}

/// Outcome of handling a key event inside [`MarkdownViewerModal`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerAction {
    Handled,
    Close,
}

impl MarkdownViewerModal {
    pub fn new(title: impl Into<String>, content: impl Into<String>, path: Option<String>) -> Self {
        Self {
            title: title.into(),
            path,
            content: content.into(),
            scroll: 0,
            viewport_height: 20,
            total_lines: 0,
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let max_scroll = self.total_lines.saturating_sub(self.viewport_height);
        self.scroll = self.scroll.saturating_add(lines).min(max_scroll);
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> ViewerAction {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => ViewerAction::Close,
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.scroll_up(1);
                ViewerAction::Handled
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.scroll_down(1);
                ViewerAction::Handled
            }
            (KeyCode::PageUp, _) | (KeyCode::Char('b'), KeyModifiers::NONE) => {
                let page = self.viewport_height.saturating_sub(2).max(1);
                self.scroll_up(page);
                ViewerAction::Handled
            }
            (KeyCode::PageDown, _) | (KeyCode::Char(' '), KeyModifiers::NONE) => {
                let page = self.viewport_height.saturating_sub(2).max(1);
                self.scroll_down(page);
                ViewerAction::Handled
            }
            (KeyCode::Home, _) | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.scroll = 0;
                ViewerAction::Handled
            }
            (KeyCode::End, _) | (KeyCode::Char('G'), _) => {
                self.scroll = self.total_lines.saturating_sub(self.viewport_height);
                ViewerAction::Handled
            }
            _ => ViewerAction::Handled,
        }
    }
}

/// Render the full-screen opaque markdown viewer inside `area`.
pub fn draw_markdown_viewer(viewer: &MarkdownViewerModal, area: Rect, buf: &mut Buffer) -> (usize, usize) {
    if area.width < 10 || area.height < 6 {
        return (0, 0);
    }
    let pal = theme::current();
    let bg_style = Style::new().fg(pal.text).bg(pal.bg);
    let panel_style = Style::new().fg(pal.text).bg(pal.panel);
    let border_style = Style::new().fg(pal.border).bg(pal.panel);

    // Clear the entire overlay rectangle (including any underline/bold modifiers
    // from the transcript behind it) so nothing bleeds through.
    for row in area.y..area.bottom() {
        for col in area.x..area.right() {
            let cell = &mut buf[(col, row)];
            cell.reset();
            cell.set_symbol(" ");
            cell.set_style(bg_style);
        }
    }

    // Top title bar (row 0 of overlay) with elevated panel tint.
    let top_row = area.y;
    for col in area.x..area.right() {
        let cell = &mut buf[(col, top_row)];
        cell.reset();
        cell.set_symbol(" ");
        cell.set_style(panel_style);
    }

    // Top rule (row 1) and footer rule (bottom - 2).
    let rule_top = area.y + 1;
    let footer_row = area.bottom() - 1;
    let rule_bot = area.bottom() - 2;
    let rule_style = Style::new().fg(pal.border).bg(pal.bg);
    for col in area.x..area.right() {
        buf[(col, rule_top)].set_symbol("─");
        buf[(col, rule_top)].set_style(rule_style);
        buf[(col, rule_bot)].set_symbol("─");
        buf[(col, rule_bot)].set_style(rule_style);
        buf[(col, footer_row)].set_symbol(" ");
        buf[(col, footer_row)].set_style(panel_style);
    }

    // Render markdown body with 2-cell horizontal padding and 1-row top breathing room.
    let content_x = area.x + 2;
    let content_w = area.width.saturating_sub(4).max(8) as usize;
    let top_pad: u16 = if area.height >= 10 { 1 } else { 0 };
    let content_top = area.y + 2 + top_pad;
    let content_h = rule_bot.saturating_sub(content_top) as usize;

    let theme_name = pal.name;
    let content_len = viewer.content.len();
    let content_hash = fnv1a_64(viewer.content.as_bytes());
    let total_lines = VIEWER_CACHE.with(|cell| {
        let mut cache = cell.borrow_mut();
        if cache.width != content_w
            || cache.theme_name != theme_name
            || cache.content_len != content_len
            || cache.content_hash != content_hash
        {
            cache.lines = markdown::render_markdown(&viewer.content, content_w);
            cache.width = content_w;
            cache.theme_name = theme_name;
            cache.content_len = content_len;
            cache.content_hash = content_hash;
        }
        cache.lines.len()
    });
    let max_scroll = total_lines.saturating_sub(content_h);
    let scroll = viewer.scroll.min(max_scroll);

    // Scroll percentage badge on the top-right of the title bar (computed first
    // so the title/path leaves clean breathing space before it).
    let pct = (scroll * 100).checked_div(max_scroll).unwrap_or(100).min(100);
    let badge = format!(" {pct}% ({total_lines} lines) ");
    let bw = textwrap::width(&badge) as u16;
    let header_title = match &viewer.path {
        Some(p) if !p.is_empty() && !viewer.title.contains(p) => {
            format!(" ◈ {}  ·  {} ", viewer.title, p)
        }
        _ => format!(" ◈ {} ", viewer.title),
    };
    let max_title_w = area.width.saturating_sub(bw + 2) as usize;
    let (ht, hw) = textwrap::truncate_ellipsis(&header_title, max_title_w);
    let _ = buf.set_stringn(
        area.x,
        top_row,
        &ht,
        hw,
        Style::new()
            .fg(pal.accent)
            .bg(pal.panel)
            .add_modifier(Modifier::BOLD),
    );
    if bw < area.width {
        let bx = area.right().saturating_sub(bw);
        let _ = buf.set_stringn(bx, top_row, &badge, bw as usize, border_style.fg(pal.muted));
    }

    VIEWER_CACHE.with(|cell| {
        let cache = cell.borrow();
        for (i, row_spans) in cache.lines.iter().skip(scroll).take(content_h).enumerate() {
            let row = content_top + i as u16;
            let mut x = content_x;
            let right = content_x + content_w as u16;
            let is_code_card = row_spans
                .first()
                .map(|s| s.text.starts_with("┃ "))
                .unwrap_or(false);
            if is_code_card {
                for col in content_x..right {
                    buf[(col, row)].set_bg(pal.panel);
                }
            }
            for span in row_spans {
                if x >= right {
                    break;
                }
                let avail = (right - x) as usize;
                let (clipped, w) = textwrap::truncate_hard(&span.text, avail);
                if w > 0 {
                    let st = if is_code_card {
                        span.style.bg(pal.panel)
                    } else if span.style.bg.is_none() {
                        span.style.bg(pal.bg)
                    } else {
                        span.style
                    };
                    let _ = buf.set_stringn(x, row, &clipped, w, st);
                    x = x.saturating_add(w as u16);
                }
            }
        }
    });

    // Subtle thumb-only scrollbar on the right edge when content overflows.
    if max_scroll > 0 && content_h > 0 {
        let gutter = area.right() - 1;
        let thumb_h = ((content_h * content_h) / total_lines.max(1)).max(1).min(content_h);
        let track_span = content_h.saturating_sub(thumb_h);
        let thumb_off = (scroll * track_span).checked_div(max_scroll).unwrap_or(0);
        for r in thumb_off..(thumb_off + thumb_h) {
            let row = content_top + r as u16;
            if row < rule_bot {
                buf[(gutter, row)].set_symbol("▐");
                buf[(gutter, row)].set_style(Style::new().fg(pal.accent).bg(pal.bg));
            }
        }
    }

    // Footer hint line.
    let hint = " q / Esc close  ·  ↑/↓/j/k scroll  ·  PgUp/PgDn page  ·  g/G top/bottom ";
    let (fh, fw) = textwrap::truncate_ellipsis(hint, area.width as usize);
    let _ = buf.set_stringn(
        area.x,
        footer_row,
        &fh,
        fw,
        Style::new().fg(pal.muted).bg(pal.panel),
    );

    (content_h, total_lines)
}
