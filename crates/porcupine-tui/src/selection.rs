//! Native mouse drag text selection and draggable scrollbar geometry.
//!
//! Everything in this module is pure geometry over **absolute terminal cells**
//! `(col, row)`: the caller (the mouse handler in [`crate::app`]) feeds raw
//! mouse coordinates, the transcript renderer blits the visible rows, and the
//! helpers here map between screen cells, display columns and text.
//!
//! # Semantics
//!
//! * **Cell coordinates.** A position is a terminal cell `(col, row)`, with the
//!   origin at the top-left of the screen (not of the transcript area). The
//!   transcript `area` supplies the offset: row `i` of the visible line slice
//!   lives at row `area.y + i` and its text starts at column `area.x`.
//! * **End-cell inclusive.** A selection is the *closed* set of cells in
//!   row-major order from [`TranscriptSelection::normalized`]'s start to its
//!   end, so dragging from the cell holding `h` to the cell holding `o` covers
//!   `hello`. [`TranscriptSelection::contains`] uses exactly the same closed
//!   range, which keeps the drawn highlight identical to the extracted text.
//! * **Display columns.** Columns are counted in terminal cells, not chars or
//!   bytes: wide (CJK / emoji) glyphs occupy two cells and combining marks
//!   occupy none, matching what the renderer blits.
//! * **Scroll offset direction.** `scroll == 0` means the tail (auto-follow);
//!   larger values scroll towards older output (matching
//!   [`crate::app::TuiApp::scroll`]).
//!
//! # Module map
//!
//! | Item | Purpose |
//! |---|---|
//! | [`TranscriptSelection`] | anchor/focus cell pair + drag state |
//! | [`word_selection_at`] | double-click: select the word under a cell |
//! | [`line_selection_at`] | triple-click: select the whole visual row |
//! | [`scrollbar_thumb`] | thumb extent for drawing the gutter track |
//! | [`scrollbar_offset`] | drag/click position on the gutter -> scroll offset |
//! | [`is_scrollbar_col`] | hit-test the gutter column |

use crate::draw::LineRef;
use ratatui::layout::Rect;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// ---------------------------------------------------------------------------
// Coordinates
// ---------------------------------------------------------------------------

/// A terminal cell in absolute screen coordinates.
///
/// A convenience wrapper around the `(col, row)` tuples used by
/// [`TranscriptSelection`]; it keeps geometry helpers readable and converts
/// losslessly to and from the tuple form.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct CellPos {
    /// Zero-based screen column (x).
    pub col: u16,
    /// Zero-based screen row (y).
    pub row: u16,
}

impl CellPos {
    /// Build a position from a `(col, row)` tuple.
    pub const fn new(col: u16, row: u16) -> Self {
        Self { col, row }
    }

    /// Convert to the `(col, row)` tuple used by [`TranscriptSelection`].
    pub const fn as_tuple(self) -> (u16, u16) {
        (self.col, self.row)
    }

    /// Build a position from a `(col, row)` tuple.
    pub const fn from_tuple(pos: (u16, u16)) -> Self {
        Self {
            col: pos.0,
            row: pos.1,
        }
    }
}

/// Clamp `pos` into `area` (columns `area.x..area.right()`, rows
/// `area.y..area.bottom()`).
///
/// Degenerate areas (zero width or height) clamp to the area origin.
pub fn clamp_to_area(pos: (u16, u16), area: Rect) -> (u16, u16) {
    let (col, row) = pos;
    let col = if area.width == 0 {
        area.x
    } else {
        col.clamp(area.x, area.right().saturating_sub(1))
    };
    let row = if area.height == 0 {
        area.y
    } else {
        row.clamp(area.y, area.bottom().saturating_sub(1))
    };
    (col, row)
}

/// The column range `[start_col, end_col]` covered on a given `row` of a
/// selection, or `None` when `row` is outside it.
///
/// This is the single source of truth for the selected region: both
/// [`TranscriptSelection::contains`] and
/// [`TranscriptSelection::extract_text`] go through it, so the highlight the
/// renderer blits and the text the clipboard receives always agree.
///
/// The region is the closed row-major interval from `start` to `end`:
///
/// * the anchor row runs from its anchor column to the row's right edge
///   (`u16::MAX`) unless it is also the focus row;
/// * the focus row runs from the left edge (`0`) through its focus column;
/// * rows strictly between are covered edge to edge;
/// * a single-row selection covers both endpoint columns and everything
///   between them.
pub fn row_cells(start: (u16, u16), end: (u16, u16), row: u16) -> Option<(u16, u16)> {
    if row < start.1 || row > end.1 {
        return None;
    }
    if row == start.1 && row == end.1 {
        return Some((start.0, end.0));
    }
    if row == start.1 {
        return Some((start.0, u16::MAX));
    }
    if row == end.1 {
        return Some((0, end.0));
    }
    Some((0, u16::MAX))
}

// ---------------------------------------------------------------------------
// TranscriptSelection
// ---------------------------------------------------------------------------

/// A mouse drag text selection over the visible transcript.
///
/// Both endpoints are absolute screen cells. The selection is only meaningful
/// while [`TranscriptSelection::dragging`] is `true` or the two cells differ;
/// [`TranscriptSelection::is_empty`] reports the latter.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TranscriptSelection {
    /// Anchor cell (absolute screen coordinates: `(col, row)`).
    pub anchor: (u16, u16),
    /// Focus cell (moved by the drag).
    pub focus: (u16, u16),
    /// `true` while a left-button drag is in progress.
    pub dragging: bool,
}

impl TranscriptSelection {
    /// Build a finished selection (drag already released) between two cells.
    pub fn between(anchor: (u16, u16), focus: (u16, u16)) -> Self {
        Self {
            anchor,
            focus,
            dragging: false,
        }
    }

    /// The normalized start/end cells in row-major order (`start <= end`).
    ///
    /// Rows are compared first, then columns, so a selection dragged upwards
    /// or to the left yields the same pair as the equivalent forward drag.
    pub fn normalized(&self) -> ((u16, u16), (u16, u16)) {
        // Row-major: rows first, then columns. Tuple ordering is column-first,
        // so compare the keys explicitly.
        let key = |p: (u16, u16)| (p.1, p.0);
        if key(self.focus) < key(self.anchor) {
            (self.focus, self.anchor)
        } else {
            (self.anchor, self.focus)
        }
    }

    /// `true` when both endpoints are the same cell (nothing is selected).
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }

    /// Reset to the empty, not-dragging state.
    pub fn clear(&mut self) {
        self.anchor = (0, 0);
        self.focus = (0, 0);
        self.dragging = false;
    }

    /// Begin a new drag selection at `(col, row)`.
    pub fn start(&mut self, col: u16, row: u16) {
        self.anchor = (col, row);
        self.focus = (col, row);
        self.dragging = true;
    }

    /// Move the focus cell while dragging.
    pub fn extend(&mut self, col: u16, row: u16) {
        self.focus = (col, row);
    }

    /// Finish the drag (the selection itself is kept).
    pub fn finish(&mut self) {
        self.dragging = false;
    }

    /// `true` when cell `(col, row)` is covered by the selection.
    ///
    /// Uses the closed row-major range of [`Self::normalized`]: the anchor and
    /// focus cells are both included, every cell in between on their rows is
    /// included, and on any row strictly between them the *whole row* is
    /// included (the range is unbounded horizontally there, exactly like the
    /// text extraction). This keeps the highlight overlay in
    /// [`crate::draw`] pixel-identical to [`Self::extract_text`].
    pub fn contains(&self, col: u16, row: u16) -> bool {
        let (start, end) = self.normalized();
        row_cells(start, end, row).is_some_and(|(lo, hi)| col >= lo && col <= hi)
    }

    /// Extract the selected text from the visible transcript `lines` laid out
    /// in `area`.
    ///
    /// Line `i` of `lines` is drawn on screen row `area.y + i` and clipped to
    /// the columns `area.x..area.right()`. After normalizing and clamping the
    /// endpoints to `area`:
    ///
    /// * a selection that lies wholly outside `area`, or whose clamped
    ///   endpoints coincide, yields an empty string;
    /// * the first row is taken from its start column to the right edge, every
    ///   row strictly in between is taken whole, and the last row is taken from
    ///   the left edge to its end column **inclusive**;
    /// * rows are trimmed of trailing whitespace and joined with `'\n'`.
    ///
    /// Columns are display columns, so wide glyphs are never split and a
    /// selection endpoint landing in the trailing half of a wide glyph snaps to
    /// that glyph's leading cell. Rows that are shorter than the requested
    /// columns simply contribute the part they have.
    pub fn extract_text(&self, lines: &[LineRef], area: Rect) -> String {
        let ((scol, srow), (ecol, erow)) = self.normalized();
        if (scol, srow) == (ecol, erow) {
            return String::new();
        }
        if area.width == 0 || area.height == 0 {
            return String::new();
        }

        // Reject selections that lie wholly outside the transcript area. An
        // endpoint that is only partially outside (a drag past the pane edge)
        // projects onto the nearest visible cell instead.
        let visible = |pos: (u16, u16)| {
            pos.0 >= area.x && pos.0 < area.right() && pos.1 >= area.y && pos.1 < area.bottom()
        };
        if !visible((scol, srow)) && !visible((ecol, erow)) {
            return String::new();
        }
        let start = clamp_to_area((scol, srow), area);
        let end = clamp_to_area((ecol, erow), area);
        // Row-major ordering: rows first, then columns.
        if (start.1, start.0) > (end.1, end.0) {
            return String::new();
        }
        // A selection that starts below the area is empty even though it clamps
        // onto the last row.
        if (srow >= area.bottom() && erow >= area.bottom())
            || (scol >= area.right() && ecol >= area.right())
        {
            return String::new();
        }

        // `start <= end` in row-major order was checked above, so the range is
        // non-empty and `start.1 <= end.1`.
        let mut out: Vec<String> = Vec::with_capacity(end.1.saturating_sub(start.1) as usize + 1);
        for row in start.1..=end.1 {
            match lines.get(row.saturating_sub(area.y) as usize) {
                // Rows past the end of the rendered slice are blank.
                None => out.push(String::new()),
                Some(line) => {
                    // Mirrors `contains`: the same column range the renderer
                    // highlights is the range whose glyphs are copied.
                    let (lo, hi) = row_cells(start, end, row).unwrap_or((area.x, u16::MAX));
                    let from = lo.max(area.x);
                    let to = hi.min(area.right().saturating_sub(1));
                    let segment = display_slice(&line.text, area, from, Some(to));
                    out.push(segment.trim_end().to_string());
                }
            }
        }
        out.join("\n")
    }
}

/// Slice `text` by *display* columns, laid out starting at `area.x`.
///
/// `from` is an absolute screen column (clamped into `area`). `to` is an
/// absolute screen column taken **inclusively**; `None` means "to the right
/// edge of `area`". Returns the glyphs whose leading cell lies inside the
/// requested range, so wide characters are never split and their trailing cell
/// produces no output of its own.
fn display_slice(text: &str, area: Rect, from: u16, to: Option<u16>) -> String {
    let from = clamp_to_area((from, area.y), area).0;
    let to = match to {
        Some(to) => clamp_to_area((to, area.y), area).0,
        None => area.right().saturating_sub(1),
    };
    if to < from {
        return String::new();
    }

    let mut out = String::new();
    let mut col = area.x;
    // `true` once the glyph currently being emitted has been added to `out`,
    // so its combining marks can follow it.
    let mut kept = false;
    for ch in text.chars() {
        // Rows are single-line: flatten any control character to a space so a
        // stray newline can never split the copied text.
        let ch = if ch == '\n' || ch == '\r' || ch == '\t' {
            ' '
        } else {
            ch
        };
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            // Combining marks ride along with the glyph they attach to and
            // never advance the cursor. They are collected even when `col` has
            // just passed `to`, because they still belong to the last glyph that
            // was emitted.
            if kept {
                out.push(ch);
            }
            continue;
        }
        if col > to {
            break;
        }
        if col + w as u16 > area.right() {
            // Would overflow the area: the renderer clips here too.
            break;
        }
        kept = col >= from && col <= to;
        if kept {
            out.push(ch);
        }
        col += w as u16;
    }
    out
}

// ---------------------------------------------------------------------------
// Word / line selection
// ---------------------------------------------------------------------------

/// The characters a "word" is made of for double-click selection.
///
/// Alphanumerics plus `_ - / . :` so identifiers, CLI flags, dotted names,
/// URLs and filesystem paths all select as one unit.
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.' | ':')
}

/// The visible text of `area` row `row`, clipped to the area, with the screen
/// column where it starts.
fn row_text(lines: &[LineRef], area: Rect, row: u16) -> Option<(String, u16)> {
    if area.width == 0 || row < area.y || row >= area.bottom() {
        return None;
    }
    let line = lines.get((row - area.y) as usize)?;
    let text = display_slice(&line.text, area, area.x, None);
    Some((text, area.x))
}

/// Cells of a display-column-indexed row, pairing every glyph with the screen
/// column of its leading cell.
///
/// `origin` is the screen column of the first glyph.
fn glyph_cells(text: &str, origin: u16) -> Vec<(u16, char)> {
    let mut cells = Vec::new();
    let mut col = origin;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w == 0 {
            continue;
        }
        cells.push((col, ch));
        col += w as u16;
    }
    cells
}

/// The word under `(col, row)` as a finished (non-dragging) selection.
///
/// A word is a run of [`is_word_char`] characters — alphanumerics plus
/// `_ - / . :` — on the single visual row at `row`. The returned selection
/// covers the whole word, inclusive of its last cell.
///
/// Returns `None` when the cell is outside the transcript area, past the end of
/// the row, or on whitespace / punctuation that is not part of a word, so a
/// double-click on empty space clears or keeps the previous selection instead
/// of producing a useless one-cell highlight.
pub fn word_selection_at(
    lines: &[LineRef],
    area: Rect,
    col: u16,
    row: u16,
) -> Option<TranscriptSelection> {
    if col < area.x || col >= area.right() {
        return None;
    }
    let (text, origin) = row_text(lines, area, row)?;
    let cells = glyph_cells(&text, origin);
    // Locate the glyph covering `col`; the trailing half of a wide glyph has no
    // cell of its own, so fall back to the glyph that spans it.
    let index = cells.iter().position(|(c, _)| *c >= col).filter(|i| {
        let next = cells.get(i + 1).map(|(c, _)| *c).unwrap_or(u16::MAX);
        col < next
    })?;
    let (_, ch) = cells[index];
    if !is_word_char(ch) {
        return None;
    }
    let mut lo = index;
    while lo > 0 && is_word_char(cells[lo - 1].1) {
        lo -= 1;
    }
    let mut hi = index;
    while hi + 1 < cells.len() && is_word_char(cells[hi + 1].1) {
        hi += 1;
    }
    Some(TranscriptSelection::between(
        (cells[lo].0, row),
        (cells[hi].0, row),
    ))
}

/// The full visual line under `(col, row)` as a finished selection
/// (triple-click).
///
/// The selection runs from the first text cell of the row to the last cell the
/// row occupies inside `area` (at least the anchor cell), so
/// [`TranscriptSelection::extract_text`] on it returns the row's trimmed text.
/// Returns `None` when `row` is outside the area or has no visible text at all.
pub fn line_selection_at(
    lines: &[LineRef],
    area: Rect,
    _col: u16,
    row: u16,
) -> Option<TranscriptSelection> {
    let (text, origin) = row_text(lines, area, row)?;
    let cells = glyph_cells(&text, origin);
    let (first_col, _) = *cells.first()?;
    // A wide glyph owns its trailing cell, so the visual row ends one cell past
    // the last glyph's leading column only when that glyph is wide.
    let last_col = cells
        .iter()
        .map(|(c, ch)| *c + (UnicodeWidthChar::width(*ch).unwrap_or(1) as u16).saturating_sub(1))
        .max()
        .unwrap_or(first_col);
    Some(TranscriptSelection::between(
        (first_col, row),
        (last_col, row),
    ))
}

// ---------------------------------------------------------------------------
// Scrollbar geometry
// ---------------------------------------------------------------------------

/// `true` when `col` is the rightmost transcript gutter column and scrolling
/// exists.
///
/// Only the column is tested — callers that need the pointer to be inside the
/// transcript must check the row themselves (or use [`clamp_to_area`]). An area
/// with no overflow (`max_scroll == 0`) or no width has no gutter.
pub fn is_scrollbar_col(area: Rect, col: u16, max_scroll: usize) -> bool {
    max_scroll > 0 && area.width > 0 && col == area.right().saturating_sub(1)
}

/// Map a gutter click/drag row to a proportional scroll offset in
/// `0..=max_scroll`.
///
/// The track runs from the top row (`area.y`), which maps to `max_scroll`
/// (oldest output), to the bottom row (`area.bottom() - 1`), which maps to `0`
/// (the tail). Rows outside the area clamp to the nearest end, so dragging the
/// pointer above or below the transcript saturates instead of wrapping.
///
/// A single-row track (`area.height <= 1`), a zero `max_scroll` and a zero
/// height all yield `0`.
pub fn scrollbar_offset(area: Rect, row: u16, max_scroll: usize) -> usize {
    if area.height <= 1 || max_scroll == 0 {
        return 0;
    }
    let top = area.y;
    let bottom = area.bottom().saturating_sub(1);
    let row = row.clamp(top, bottom);
    let rel = (row - top) as f64;
    let span = (bottom - top) as f64;
    let frac = rel / span;
    let offset = ((1.0 - frac) * max_scroll as f64).round() as usize;
    offset.min(max_scroll)
}

/// Thumb extent `(top_row, bottom_row)` for the gutter scrollbar, or `None`
/// when there is nothing to scroll.
///
/// The thumb height is `max(1, round(height * viewport_height / total_lines))`
/// and it slides inside `area` in proportion to `scroll`: `scroll == 0` pins it
/// to the bottom (the tail) and the maximum scroll pins it to the top. `None`
/// is returned when the area is empty, when `total_lines <= viewport_height`
/// (no overflow, so no scrollbar) or when `viewport_height == 0`.
pub fn scrollbar_thumb(
    area: Rect,
    total_lines: usize,
    viewport_height: usize,
    scroll: usize,
) -> Option<(u16, u16)> {
    if area.height == 0 || area.width == 0 || viewport_height == 0 {
        return None;
    }
    if total_lines <= viewport_height {
        return None;
    }
    let max_scroll = total_lines - viewport_height;
    let height = area.height as usize;
    let thumb = ((height as f64) * (viewport_height as f64) / (total_lines as f64)).round();
    let thumb = (thumb as usize).max(1).min(height);
    let scroll = scroll.min(max_scroll);
    // `scroll == max_scroll` -> top, `scroll == 0` -> bottom.
    let max_top = height - thumb;
    let frac = (max_scroll - scroll) as f64 / max_scroll as f64;
    let top = area.y + (frac * max_top as f64).round() as u16;
    let top = top.min(area.bottom().saturating_sub(thumb as u16));
    Some((top, top + thumb as u16 - 1))
}

// ---------------------------------------------------------------------------
// Display-width helpers
// ---------------------------------------------------------------------------

/// Display width of `s` in terminal cells (exposed for callers that need to
/// line up mouse columns with rendered rows).
pub fn display_width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Style;

    fn line(text: &str) -> LineRef {
        LineRef {
            text: text.to_string(),
            style: Style::default(),
            spans: None,
        }
    }

    fn area(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect::new(x, y, w, h)
    }

    #[test]
    fn interior_cells_are_fully_covered() {
        // Anchor (2,1), focus (4,3): the anchor row runs from the anchor column
        // to the row's right edge, the focus row from the left edge through the
        // focus column, and the row between is covered edge to edge.
        let sel = TranscriptSelection::between((2, 1), (4, 3));
        assert!(sel.contains(2, 1), "the anchor cell is inside");
        assert!(sel.contains(4, 3), "the focus cell is inside");
        assert!(sel.contains(4, 1), "the anchor row is covered to the right");
        assert!(sel.contains(3, 1), "cells right of the anchor on row 1");
        assert!(sel.contains(2, 3), "the focus row is covered from the left");
        assert!(sel.contains(0, 2), "middle rows span edge to edge");
        assert!(
            sel.contains(60000, 2),
            "middle rows are unbounded horizontally"
        );
        assert!(!sel.contains(1, 1), "left of the anchor on the anchor row");
        assert!(!sel.contains(5, 3), "right of the focus on the focus row");
        assert!(
            !sel.contains(2, 0),
            "the row above the anchor is never covered"
        );
        assert!(
            !sel.contains(2, 4),
            "the row below the focus is never covered"
        );
    }

    #[test]
    fn wide_glyphs_map_to_display_columns() {
        let a = area(0, 0, 10, 1);
        let lines = vec![line("a\u{4f60}b")];
        let sel = TranscriptSelection::between((0, 0), (3, 0));
        assert_eq!(sel.extract_text(&lines, a), "a\u{4f60}b");
        // Ending on the trailing half of the wide glyph keeps the glyph.
        let sel = TranscriptSelection::between((0, 0), (2, 0));
        assert_eq!(sel.extract_text(&lines, a), "a\u{4f60}");
    }
}
