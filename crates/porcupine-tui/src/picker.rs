//! Reusable centered modal picker used by `/theme`, `/model`, `/thinking`,
//! `/resume` and `/login`.
//!
//! The picker is pure state ([`Picker`]) plus a buffer renderer
//! ([`draw_picker`]) so it can be driven entirely by unit tests. It supports:
//!
//! - a fuzzy filter input at the top (see [`crate::fuzzy`]),
//! - a scrollable list with Up/Down/PgUp/PgDn/Home/End navigation,
//! - a left selection marker, item badges and right-aligned detail,
//! - an optional second step with a plain [`InputField`] (the `/login` method
//!   picker) and a masked [`InputField`] (the API key), rendered as `••••`,
//! - a [`PickerOutcome`] that tells the app what the user did.

use crate::fuzzy::fuzzy_filter;
use crate::textwrap;
use crate::theme;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::layout::Rect;
use ratatui::style::Style;

/// Maximum on-screen height of the list body.
const MAX_VISIBLE_ROWS: usize = 10;
/// Preferred modal width (clamped to the terminal).
const MAX_MODAL_WIDTH: u16 = 80;

/// One row in a picker list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerItem {
    /// Stable identifier returned in [`PickOutcome`] when confirmed.
    pub id: String,
    /// Primary text (this is what the fuzzy filter matches against).
    pub label: String,
    /// Short marker drawn before the label: `✓` (configured), `○` (not
    /// configured), `●` (active) or empty.
    pub marker: String,
    /// Short tag drawn after the label: `[OAuth]`, `[API key]`, … .
    pub badge: String,
    /// Right-aligned context (context window, message count, timestamp).
    pub detail: String,
    /// Checklist state used by the multi-select picker (`/scoped-models`).
    /// In a single-select picker it is ignored; in a multi-select picker every
    /// row draws `[x]` (checked) or `[ ]` (not checked).
    pub checked: bool,
}

impl PickerItem {
    /// A plain item with `id` and `label` and nothing else.
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            marker: String::new(),
            badge: String::new(),
            detail: String::new(),
            checked: false,
        }
    }

    /// Set the checklist state of this row (multi-select pickers only).
    pub fn with_checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn with_marker(mut self, marker: impl Into<String>) -> Self {
        self.marker = marker.into();
        self
    }

    pub fn with_badge(mut self, badge: impl Into<String>) -> Self {
        self.badge = badge.into();
        self
    }

    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }
}

/// A one-line text field with a byte cursor.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputField {
    pub text: String,
    pub cursor: usize,
}

impl InputField {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// Insert a character at the cursor.
    pub fn insert(&mut self, c: char) {
        if self.cursor > self.text.len() {
            self.cursor = self.text.len();
        }
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    /// Insert a whole string at the cursor (bracketed paste). Newlines are
    /// dropped: this is a single-line field.
    pub fn insert_str(&mut self, s: &str) {
        let clean: String = s.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        if clean.is_empty() {
            return;
        }
        let cursor = self.cursor.min(self.text.len());
        self.text.insert_str(cursor, &clean);
        self.cursor = cursor + clean.len();
    }

    /// Delete the character before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor == 0 || self.text.is_empty() {
            return;
        }
        let prev = self.text[..self.cursor.min(self.text.len())]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
        self.text
            .replace_range(prev..self.cursor.min(self.text.len()), "");
        self.cursor = prev;
    }

    /// Delete the character under the cursor.
    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let next = self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.text.len());
        self.text.replace_range(self.cursor..next, "");
    }

    pub fn left(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.cursor = self.text[..self.cursor.min(self.text.len())]
            .char_indices()
            .next_back()
            .map(|(i, _)| i)
            .unwrap_or(0);
    }

    pub fn right(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.cursor = self.text[self.cursor..]
            .char_indices()
            .nth(1)
            .map(|(i, _)| self.cursor + i)
            .unwrap_or(self.text.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.text.len();
    }

    /// Display text: `•`-masked when `masked`, otherwise the raw text.
    pub fn display(&self, masked: bool) -> String {
        if masked {
            "•".repeat(self.text.chars().count())
        } else {
            self.text.clone()
        }
    }
}

/// What a modal returned for one key press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PickOutcome {
    /// The key was consumed, nothing else to do.
    None,
    /// Confirmed the highlighted item (Enter).
    Picked { id: String, label: String },
    /// Esc pressed on the first step.
    Cancelled,
    /// Esc pressed on the second step: the modal stepped back to the list.
    SteppedBack,
    /// The second step was confirmed (Enter).
    Submitted {
        /// Step 1 pick (provider).
        first: String,
        /// Step 2 pick (method label), `""` when the second step was a masked
        /// text field.
        second: String,
        /// Masked field contents, `None` when the second step was a list.
        input: Option<String>,
    },
}

/// Optional second step shown after confirming a first-step pick.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecondStep {
    /// Modal title for step 2.
    pub title: String,
    /// Choices for step 2. Empty means "masked text field".
    pub items: Vec<PickerItem>,
    /// Prompt shown above the masked field.
    pub prompt: String,
    /// True while the second step asks for a secret.
    pub masked: bool,
}

/// The modal picker state.
#[derive(Debug, Clone)]
pub struct Picker {
    /// Title in the modal's top border.
    pub title: String,
    /// Grey hint drawn on the modal's bottom border.
    pub hint: String,
    /// Unfiltered items.
    pub items: Vec<PickerItem>,
    /// Fuzzy filter query.
    pub query: String,
    /// Indices into `items` after filtering, best match first.
    pub visible: Vec<usize>,
    /// Highlighted row (index into `visible`).
    pub selected: usize,
    /// First visible row inside `visible` (scrolling window).
    pub scroll: usize,
    /// Optional second step (e.g. login method, API key).
    pub second: Option<SecondStep>,
    /// Step-1 pick while the second step is active.
    pub first_pick: Option<String>,
    /// Step-2 highlight when the second step is a list.
    pub second_selected: usize,
    /// Step-2 masked input field.
    pub second_input: InputField,
    /// Label of the step-2 list, for display.
    pub second_pick: Option<String>,
    /// Multi-select mode (`/scoped-models`): Space toggles `[x]` / `[ ]` on
    /// the highlighted row and Enter confirms the whole checked set. `None`
    /// means single-select, whose behavior is unchanged.
    pub multi: Option<MultiSelect>,
}

/// Checklist configuration for a multi-select [`Picker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MultiSelect {
    /// Screen-reader / hint label used when the picker reports a confirmation.
    pub title: String,
    /// Rows checked when the picker opened (ids of `PickerItem`).
    pub initial: Vec<String>,
}

impl Picker {
    /// New picker with the given title and items; nothing selected yet beyond
    /// the first row.
    pub fn new(title: impl Into<String>, items: Vec<PickerItem>) -> Self {
        let mut picker = Self {
            title: title.into(),
            hint: "↑/↓ move · PgUp/PgDn page · Enter select · Esc cancel".to_string(),
            items,
            query: String::new(),
            visible: Vec::new(),
            selected: 0,
            scroll: 0,
            second: None,
            first_pick: None,
            second_selected: 0,
            second_input: InputField::new(),
            second_pick: None,
            multi: None,
        };
        picker.refilter();
        picker
    }

    /// Convert this picker into a multi-select checklist. Rows whose `id` is in
    /// `checked` start checked; every other row starts unchecked.
    pub fn into_multi(mut self, checked: &[String]) -> Self {
        for item in self.items.iter_mut() {
            item.checked = checked.contains(&item.id);
        }
        self.multi = Some(MultiSelect {
            title: self.title.clone(),
            initial: checked.to_vec(),
        });
        self
    }

    /// True while the picker is a multi-select checklist.
    pub fn is_multi(&self) -> bool {
        self.multi.is_some()
    }

    /// Ids of every checked row, in list order (not filter order).
    pub fn checked_ids(&self) -> Vec<String> {
        self.items
            .iter()
            .filter(|i| i.checked)
            .map(|i| i.id.clone())
            .collect()
    }

    /// Toggle the `checked` flag of the highlighted row. Returns `true` when a
    /// row was toggled (`false` when the list has no matches).
    pub fn toggle_selected(&mut self) -> bool {
        let Some(&idx) = self.visible.get(self.selected) else {
            return false;
        };
        if let Some(item) = self.items.get_mut(idx) {
            item.checked = !item.checked;
            return true;
        }
        false
    }

    /// Replace the checklist state: every row's `checked` flag is set from
    /// `checked` (ids present = checked).
    pub fn set_checked(&mut self, checked: &[String]) {
        for item in self.items.iter_mut() {
            item.checked = checked.contains(&item.id);
        }
        if let Some(multi) = self.multi.as_mut() {
            multi.initial = checked.to_vec();
        }
    }

    /// Replace the items (keeps the current query and picks the first row).
    pub fn set_items(&mut self, items: Vec<PickerItem>) {
        self.items = items;
        self.selected = 0;
        self.scroll = 0;
        self.refilter();
    }

    /// True while the second step is showing.
    pub fn in_second_step(&self) -> bool {
        self.second.is_some()
    }

    /// The highlighted step-1 item, if any.
    pub fn selected_item(&self) -> Option<&PickerItem> {
        self.visible
            .get(self.selected)
            .and_then(|i| self.items.get(*i))
    }

    /// The highlighted step-2 item, if the second step is a list with rows.
    pub fn selected_second(&self) -> Option<&PickerItem> {
        let second = self.second.as_ref()?;
        second.items.get(self.second_selected)
    }

    /// Recompute `visible` from `query` and clamp the highlight.
    pub fn refilter(&mut self) {
        self.visible = fuzzy_filter(&self.items, &self.query, |i| i.label.clone());
        if self.visible.is_empty() {
            self.selected = 0;
            self.scroll = 0;
        } else if self.selected >= self.visible.len() {
            self.selected = self.visible.len() - 1;
            self.clamp_scroll();
        }
    }

    /// Number of rows the list body currently shows.
    pub fn page_len(&self) -> usize {
        self.visible.len().min(MAX_VISIBLE_ROWS)
    }

    /// Keep `selected` visible inside the scroll window.
    fn clamp_scroll(&mut self) {
        let page = self.page_len().max(1);
        if self.selected < self.scroll {
            self.scroll = self.selected;
        }
        if self.selected >= self.scroll + page {
            self.scroll = self.selected.saturating_sub(page - 1);
        }
        if self.scroll + page > self.visible.len() {
            self.scroll = self.visible.len().saturating_sub(page);
        }
    }

    fn move_selection(&mut self, delta: i32) -> bool {
        if self.visible.is_empty() {
            return false;
        }
        let last = self.visible.len() - 1;
        let cur = self.selected.min(last) as i32;
        let next = (cur + delta).clamp(0, last as i32) as usize;
        let changed = next != self.selected;
        self.selected = next;
        self.clamp_scroll();
        changed
    }

    fn page(&mut self, down: bool) -> bool {
        if self.visible.is_empty() {
            return false;
        }
        let page = self.page_len().max(1) as i32;
        self.move_selection(if down { page } else { -page })
    }

    /// Feed one key event to the modal. Returns the outcome and whether the
    /// highlighted step-1 row changed (so `/theme` can live-preview).
    pub fn handle_key(&mut self, key: KeyEvent) -> (PickOutcome, bool) {
        if self.in_second_step() {
            return (self.handle_second_key(key), false);
        }
        let mut selection_changed = false;
        let multi = self.multi.is_some();
        match key.code {
            KeyCode::Esc => (PickOutcome::Cancelled, false),
            // Space toggles the highlighted checklist row in multi-select mode
            // (in single-select mode it keeps typing into the filter).
            KeyCode::Char(' ') if multi => {
                self.toggle_selected();
                (PickOutcome::None, false)
            }
            KeyCode::Enter => match self.selected_item() {
                None => (PickOutcome::None, false),
                Some(item) => {
                    let picked = PickOutcome::Picked {
                        id: item.id.clone(),
                        label: item.label.clone(),
                    };
                    (picked, false)
                }
            },
            KeyCode::Up => {
                selection_changed = self.move_selection(-1);
                (PickOutcome::None, selection_changed)
            }
            KeyCode::Down => {
                selection_changed = self.move_selection(1);
                (PickOutcome::None, selection_changed)
            }
            KeyCode::PageUp => {
                selection_changed = self.page(false);
                (PickOutcome::None, selection_changed)
            }
            KeyCode::PageDown => {
                selection_changed = self.page(true);
                (PickOutcome::None, selection_changed)
            }
            KeyCode::Home => {
                selection_changed = self.selected != 0;
                self.selected = 0;
                self.clamp_scroll();
                (PickOutcome::None, selection_changed)
            }
            KeyCode::End => {
                let last = self.visible.len().saturating_sub(1);
                selection_changed = self.selected != last;
                self.selected = last;
                self.clamp_scroll();
                (PickOutcome::None, selection_changed)
            }
            KeyCode::Backspace => {
                if self.query.pop().is_some() {
                    self.selected = 0;
                    self.scroll = 0;
                    self.refilter();
                    selection_changed = true;
                }
                (PickOutcome::None, selection_changed)
            }
            KeyCode::Char('u')
                if key
                    .modifiers
                    .contains(ratatui::crossterm::event::KeyModifiers::CONTROL) =>
            {
                self.query.clear();
                self.selected = 0;
                self.scroll = 0;
                self.refilter();
                (PickOutcome::None, true)
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .contains(ratatui::crossterm::event::KeyModifiers::CONTROL)
                    && !key
                        .modifiers
                        .contains(ratatui::crossterm::event::KeyModifiers::ALT) =>
            {
                self.query.push(c);
                self.selected = 0;
                self.scroll = 0;
                self.refilter();
                (PickOutcome::None, true)
            }
            _ => (PickOutcome::None, false),
        }
    }

    /// Keys while a second step is active.
    fn handle_second_key(&mut self, key: KeyEvent) -> PickOutcome {
        let Some(second) = self.second.as_ref() else {
            return PickOutcome::None;
        };
        let is_list = !second.items.is_empty();
        let masked = second.masked;
        match key.code {
            KeyCode::Esc => {
                self.second = None;
                self.second_pick = None;
                self.second_selected = 0;
                self.second_input = InputField::new();
                PickOutcome::SteppedBack
            }
            KeyCode::Up if is_list => {
                self.second_selected = self.second_selected.saturating_sub(1);
                PickOutcome::None
            }
            KeyCode::Down if is_list => {
                let last = second.items.len().saturating_sub(1);
                self.second_selected = (self.second_selected + 1).min(last);
                PickOutcome::None
            }
            KeyCode::PageUp if is_list => {
                self.second_selected = self.second_selected.saturating_sub(MAX_VISIBLE_ROWS);
                PickOutcome::None
            }
            KeyCode::PageDown if is_list => {
                let last = second.items.len().saturating_sub(1);
                self.second_selected = (self.second_selected + MAX_VISIBLE_ROWS).min(last);
                PickOutcome::None
            }
            KeyCode::Enter => {
                let first = self.first_pick.clone().unwrap_or_default();
                if is_list {
                    match second.items.get(self.second_selected) {
                        None => PickOutcome::None,
                        Some(item) => PickOutcome::Submitted {
                            first,
                            second: item.label.clone(),
                            input: None,
                        },
                    }
                } else {
                    PickOutcome::Submitted {
                        first,
                        second: String::new(),
                        input: Some(self.second_input.text.clone()),
                    }
                }
            }
            KeyCode::Backspace if !is_list => {
                self.second_input.backspace();
                PickOutcome::None
            }
            KeyCode::Delete if !is_list => {
                self.second_input.delete();
                PickOutcome::None
            }
            KeyCode::Left if !is_list => {
                self.second_input.left();
                PickOutcome::None
            }
            KeyCode::Right if !is_list => {
                self.second_input.right();
                PickOutcome::None
            }
            KeyCode::Home if !is_list => {
                self.second_input.home();
                PickOutcome::None
            }
            KeyCode::End if !is_list => {
                self.second_input.end();
                PickOutcome::None
            }
            KeyCode::Char(c)
                if !is_list
                    && !key
                        .modifiers
                        .contains(ratatui::crossterm::event::KeyModifiers::CONTROL)
                    && !key
                        .modifiers
                        .contains(ratatui::crossterm::event::KeyModifiers::ALT) =>
            {
                self.second_input.insert(c);
                PickOutcome::None
            }
            _ => {
                let _ = masked;
                PickOutcome::None
            }
        }
    }

    /// Insert pasted text into the active field (the step-2 masked input, or
    /// the filter query).
    pub fn handle_paste(&mut self, text: &str) {
        if self.in_second_step() {
            let is_list = self
                .second
                .as_ref()
                .map(|s| !s.items.is_empty())
                .unwrap_or(true);
            if !is_list {
                self.second_input.insert_str(text);
            }
            return;
        }
        let clean: String = text.chars().filter(|c| *c != '\n' && *c != '\r').collect();
        if clean.is_empty() {
            return;
        }
        self.query.push_str(&clean);
        self.selected = 0;
        self.scroll = 0;
        self.refilter();
    }
}

/// Write `text` at `(x, row)`, clipped to `max` cells, resetting each cell
/// first so no glyph from the transcript shows through the modal.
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
        if used + cw > max || cx >= area.right() {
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
        // Wide glyphs blank the cell they cover so no stale content shows.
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

/// The rectangle the modal occupies inside `area` (centered, clamped).
pub fn modal_rect(area: Rect) -> Rect {
    if area.width < 8 || area.height < 5 {
        return Rect::new(area.x, area.y, area.width, area.height);
    }
    let width = MAX_MODAL_WIDTH.min(area.width.saturating_sub(4)).max(8);
    // rows: top border + filter + rule + list + hint (bottom border)
    let rows = 4u16 + MAX_VISIBLE_ROWS as u16;
    let height = rows.min(area.height.saturating_sub(2)).max(5);
    let x = area.x + (area.width - width) / 2;
    let y = area.y + (area.height - height) / 2;
    Rect::new(x, y, width, height)
}

/// Draw the modal centered inside `area`.
pub fn draw_picker(picker: &Picker, area: Rect, buf: &mut Buffer) -> Rect {
    let rect = modal_rect(area);
    if rect.width < 4 || rect.height < 4 {
        return rect;
    }
    let pal = theme::current();
    let panel_bg = Style::new().bg(pal.panel);
    let left = rect.x;
    let right = rect.x + rect.width - 1;
    let top = rect.y;
    let bottom = rect.y + rect.height - 1;

    // Clear every cell inside the modal to an opaque panel surface so nothing
    // behind the overlay (startup banner, panel dividers, chat) bleeds through.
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
    let corners = ("\u{256d}", "\u{256e}", "\u{2570}", "\u{256f}");
    put(buf, left, top, corners.0, 1, border);
    put(buf, right, top, corners.1, 1, border);
    put(buf, left, bottom, corners.2, 1, border);
    put(buf, right, bottom, corners.3, 1, border);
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

    // Title overlaid on the top border.
    let title = if picker.in_second_step() {
        picker
            .second
            .as_ref()
            .map(|s| s.title.clone())
            .unwrap_or_else(|| picker.title.clone())
    } else {
        picker.title.clone()
    };
    let title_text = format!(" {title} ");
    let (tt, tw) = textwrap::truncate_hard(&title_text, (right - left - 3) as usize);
    if tw > 0 {
        put(
            buf,
            left + 2,
            top,
            &tt,
            tw,
            theme::accent_bold().patch(panel_bg),
        );
    }

    // Hint overlaid on the bottom border, right-aligned.
    if rect.width > 20 {
        let hint = format!(" {} ", picker.hint);
        let max = (right - left - 3) as usize;
        let (h, hw) = textwrap::truncate_hard(&hint, max);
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

    let inner_left = left + 2;
    let inner_right = right.saturating_sub(1);
    let inner_w = inner_right.saturating_sub(inner_left) as usize;
    if inner_w < 4 || rect.height < 5 {
        return rect;
    }

    let mut row = top + 1;

    if picker.in_second_step() {
        draw_second_step(picker, buf, row, inner_left, inner_right, panel_bg);
        return rect;
    }

    // Filter input row. In multi-select mode the checked count is shown on
    // the right of the same row so the user always knows the selection size.
    let cursor = "▏";
    let counter = if picker.is_multi() {
        format!("{} checked ", picker.checked_ids().len())
    } else {
        String::new()
    };
    let counter_w = textwrap::width(&counter);
    let filter_w = if counter_w > 0 && inner_w > counter_w + 12 {
        inner_w - counter_w
    } else {
        inner_w
    };
    let shown = format!("\u{2315} {cursor}{}", picker.query);
    let (line, lw) = textwrap::truncate_hard(&shown, filter_w);
    put(
        buf,
        inner_left,
        row,
        &line,
        lw,
        theme::base().patch(panel_bg),
    );
    if counter_w > 0 && counter_w <= inner_w {
        let (c, cw) = textwrap::truncate_hard(&counter, counter_w);
        put(
            buf,
            inner_right.saturating_sub(cw as u16),
            row,
            &c,
            cw,
            theme::muted().patch(panel_bg),
        );
    }
    row += 1;
    // Rule under the filter.
    if row < bottom {
        let rule = "\u{2500}".repeat(inner_w);
        put(
            buf,
            inner_left,
            row,
            &rule,
            inner_w,
            theme::border().patch(panel_bg),
        );
        row += 1;
    }

    // List body.
    let body_rows = bottom.saturating_sub(row) as usize;
    if picker.visible.is_empty() {
        let msg = format!("no matches for '{}'", picker.query);
        let (m, mw) = textwrap::truncate_ellipsis(&msg, inner_w);
        put(buf, inner_left, row, &m, mw, theme::muted().patch(panel_bg));
        return rect;
    }
    let page = picker.page_len().min(body_rows.max(1));
    let first = picker.scroll.min(picker.visible.len().saturating_sub(1));
    for i in 0..page {
        let Some(&item_idx) = picker.visible.get(first + i) else {
            break;
        };
        let Some(item) = picker.items.get(item_idx) else {
            break;
        };
        let is_sel = first + i == picker.selected;
        draw_item_row(
            buf,
            row + i as u16,
            inner_left,
            inner_right,
            item,
            is_sel,
            picker.is_multi(),
            panel_bg,
        );
    }
    // Scrollbar-ish counter when the list overflows.
    if picker.visible.len() > page && inner_w > 8 {
        let counter = format!(" {}/{} ", picker.selected + 1, picker.visible.len());
        let (c, cw) = textwrap::truncate_hard(&counter, inner_w);
        if cw < inner_w {
            put(
                buf,
                inner_right - cw as u16,
                row + page as u16 - 1,
                &c,
                cw,
                theme::muted().patch(panel_bg),
            );
        }
    }
    rect
}

/// Draw one list row: marker, label, badge, right-aligned detail. In
/// multi-select mode a `[x]` / `[ ]` checkbox leads the row.
#[allow(clippy::too_many_arguments)]
fn draw_item_row(
    buf: &mut Buffer,
    row: u16,
    left: u16,
    right: u16,
    item: &PickerItem,
    selected: bool,
    multi: bool,
    panel_bg: Style,
) {
    if row >= buf.area.bottom() || right <= left {
        return;
    }
    let width = (right - left) as usize;
    if selected {
        // Paint the whole row in the accent highlight.
        let fill = " ".repeat(width);
        put(
            buf,
            left,
            row,
            &fill,
            width,
            Style::new().bg(theme::current().accent),
        );
    }
    let fg = if selected {
        Style::new()
            .fg(theme::current().bg)
            .bg(theme::current().accent)
    } else {
        Style::new()
            .fg(theme::current().text)
            .bg(theme::current().panel)
    };
    let dim = if selected {
        fg
    } else {
        Style::new()
            .fg(theme::current().muted)
            .bg(theme::current().panel)
    };
    let accent = if selected {
        fg
    } else {
        Style::new()
            .fg(theme::current().accent)
            .bg(theme::current().panel)
    };
    let _ = panel_bg;

    let mut parts: Vec<(String, Style)> = Vec::new();
    // Selection marker column.
    let sel_marker = if selected { "▸ " } else { "  " };
    parts.push((sel_marker.to_string(), accent));
    if multi {
        // Checklist column: `[x]` when checked, `[ ]` when not.
        parts.push((
            if item.checked { "[x] " } else { "[ ] " }.to_string(),
            accent,
        ));
    }
    if !item.marker.is_empty() {
        parts.push((format!("{} ", item.marker), accent));
    }
    parts.push((item.label.clone(), fg));
    if !item.badge.is_empty() {
        parts.push((format!(" {}", item.badge), dim));
    }

    // Fill from the left, then right-align the detail if it still fits.
    let mut x = left;
    let detail_w = if item.detail.is_empty() {
        0
    } else {
        textwrap::width(&item.detail)
    };
    // Leave room for the right-aligned detail + one space.
    let limit = if detail_w > 0 && detail_w + 2 < width {
        width - detail_w - 1
    } else {
        width
    };
    for (text, style) in &parts {
        if x >= left + limit as u16 {
            break;
        }
        let avail = (left + limit as u16).saturating_sub(x) as usize;
        let w = put(buf, x, row, text, avail, *style);
        x += w;
    }
    if detail_w > 0 && detail_w + 1 < width {
        let (d, dw) = textwrap::truncate_ellipsis(&item.detail, detail_w);
        let dx = right - dw as u16;
        put(buf, dx, row, &d, dw, dim);
    }
}

/// Draw the second step (login method list, or masked API key input).
fn draw_second_step(
    picker: &Picker,
    buf: &mut Buffer,
    mut row: u16,
    inner_left: u16,
    inner_right: u16,
    panel_bg: Style,
) {
    let Some(second) = picker.second.as_ref() else {
        return;
    };
    let inner_w = inner_right.saturating_sub(inner_left) as usize;
    if second.items.is_empty() {
        // Masked text field.
        let prompt = if second.prompt.is_empty() {
            "API key:".to_string()
        } else {
            second.prompt.clone()
        };
        let (p, pw) = textwrap::truncate_ellipsis(&prompt, inner_w);
        put(
            buf,
            inner_left,
            row,
            &p,
            pw,
            theme::accent().patch(panel_bg),
        );
        row += 1;
        let masked = picker.second_input.display(second.masked);
        let shown = format!("\u{2039}{masked}\u{203a}");
        let (line, lw) = textwrap::truncate_hard(&shown, inner_w);
        put(
            buf,
            inner_left,
            row,
            &line,
            lw,
            theme::base().patch(panel_bg),
        );
    } else {
        let page = second.items.len().min(MAX_VISIBLE_ROWS);
        for (i, item) in second.items.iter().take(page).enumerate() {
            draw_item_row(
                buf,
                row + i as u16,
                inner_left,
                inner_right,
                item,
                i == picker.second_selected,
                false,
                panel_bg,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme;
    use ratatui::crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn items(labels: &[&str]) -> Vec<PickerItem> {
        labels.iter().map(|l| PickerItem::new(*l, *l)).collect()
    }

    #[test]
    fn filter_reorders_live_and_backspace_restores() {
        let mut p = Picker::new(
            "pick",
            items(&["gpt-4o", "claude-sonnet-4", "claude-opus-4"]),
        );
        assert_eq!(p.visible.len(), 3);
        for c in "opus".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.visible.len(), 1);
        assert_eq!(
            p.selected_item().map(|i| i.label.as_str()),
            Some("claude-opus-4")
        );
        for _ in 0..4 {
            p.handle_key(key(KeyCode::Backspace));
        }
        assert_eq!(p.visible.len(), 3);
        assert_eq!(p.query, "");
    }

    #[test]
    fn navigation_and_paging_are_clamped() {
        let labels: Vec<String> = (0..25).map(|i| format!("item-{i:02}")).collect();
        let refs: Vec<&str> = labels.iter().map(|s| s.as_str()).collect();
        let mut p = Picker::new("pick", items(&refs));
        assert_eq!(p.page_len(), MAX_VISIBLE_ROWS);
        p.handle_key(key(KeyCode::Up));
        assert_eq!(p.selected, 0, "up at the top is a clamp");
        p.handle_key(key(KeyCode::PageDown));
        assert_eq!(p.selected, MAX_VISIBLE_ROWS);
        assert!(p.scroll > 0, "the window must follow the selection");
        p.handle_key(key(KeyCode::PageUp));
        assert_eq!(p.selected, 0);
        assert_eq!(p.scroll, 0);
        p.handle_key(key(KeyCode::End));
        assert_eq!(p.selected, 24);
        p.handle_key(key(KeyCode::Down));
        assert_eq!(p.selected, 24);
        p.handle_key(key(KeyCode::Home));
        assert_eq!(p.selected, 0);
    }

    #[test]
    fn enter_returns_the_highlighted_item_and_esc_cancels() {
        let mut p = Picker::new("pick", items(&["alpha", "beta"]));
        p.handle_key(key(KeyCode::Down));
        let (out, _) = p.handle_key(key(KeyCode::Enter));
        assert_eq!(
            out,
            PickOutcome::Picked {
                id: "beta".to_string(),
                label: "beta".to_string()
            }
        );
        let (out, _) = p.handle_key(key(KeyCode::Esc));
        assert_eq!(out, PickOutcome::Cancelled);
    }

    #[test]
    fn enter_with_no_matches_is_a_noop() {
        let mut p = Picker::new("pick", items(&["alpha"]));
        for c in "zzz".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert!(p.visible.is_empty());
        let (out, _) = p.handle_key(key(KeyCode::Enter));
        assert_eq!(out, PickOutcome::None);
    }

    #[test]
    fn masked_input_field_masks_and_edits() {
        let mut f = InputField::new();
        for c in "sk-abc".chars() {
            f.insert(c);
        }
        assert_eq!(f.display(true), "••••••");
        assert_eq!(f.display(false), "sk-abc");
        f.backspace();
        assert_eq!(f.display(false), "sk-ab");
        f.left();
        f.delete();
        assert_eq!(f.display(false), "sk-a");
        f.home();
        f.insert('x');
        assert_eq!(f.display(false), "xsk-a");
        f.end();
        f.insert_str("123");
        assert_eq!(f.display(false), "xsk-a123");
    }

    #[test]
    fn second_step_esc_steps_back_then_cancels() {
        let mut p = Picker::new("pick", items(&["p1"]));
        p.first_pick = Some("p1".to_string());
        p.second = Some(SecondStep {
            title: "method".to_string(),
            items: items(&["OAuth", "API key"]),
            prompt: String::new(),
            masked: false,
        });
        assert!(p.in_second_step());
        p.handle_key(key(KeyCode::Down));
        assert_eq!(
            p.selected_second().map(|i| i.label.as_str()),
            Some("API key")
        );
        let out = p.handle_key(key(KeyCode::Esc)).0;
        assert_eq!(out, PickOutcome::SteppedBack);
        assert!(!p.in_second_step());
        let out = p.handle_key(key(KeyCode::Esc)).0;
        assert_eq!(out, PickOutcome::Cancelled);
    }

    #[test]
    fn second_step_submit_carries_input() {
        let mut p = Picker::new("pick", items(&["p1"]));
        p.first_pick = Some("p1".to_string());
        p.second = Some(SecondStep {
            title: "api key".to_string(),
            items: Vec::new(),
            prompt: "key:".to_string(),
            masked: true,
        });
        for c in "abc".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        let out = p.handle_key(key(KeyCode::Enter)).0;
        assert_eq!(
            out,
            PickOutcome::Submitted {
                first: "p1".to_string(),
                second: String::new(),
                input: Some("abc".to_string())
            }
        );
    }

    #[test]
    fn modal_rect_is_centered_and_clamped_on_narrow_terminals() {
        let big = modal_rect(Rect::new(0, 0, 120, 30));
        assert_eq!(big.width, MAX_MODAL_WIDTH);
        assert!(big.x >= 1 && big.y >= 1);
        assert!(big.x + big.width <= 120 && big.y + big.height <= 30);
        let narrow = modal_rect(Rect::new(0, 0, 20, 12));
        assert!(
            narrow.width <= 16,
            "modal must clamp on narrow terminals: {narrow:?}"
        );
        assert!(narrow.height <= 10);
        // degenerate sizes never panic
        let _ = modal_rect(Rect::new(0, 0, 4, 3));
        let _ = modal_rect(Rect::new(0, 0, 0, 0));
    }

    #[test]
    fn draw_picker_renders_inside_a_test_buffer() {
        let mut p = Picker::new(
            "Select model",
            vec![
                PickerItem::new("claude-sonnet-4", "claude-sonnet-4")
                    .with_marker("●")
                    .with_badge("[anthropic]")
                    .with_detail("200k"),
                PickerItem::new("gpt-4o", "gpt-4o").with_detail("128k"),
            ],
        );
        p.handle_key(key(KeyCode::Down));
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        let rect = draw_picker(&p, area, &mut buf);
        assert!(rect.width > 10 && rect.height >= 5);
        let mut text = String::new();
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("Select model"), "{text}");
        assert!(text.contains("claude-sonnet-4"), "{text}");
        assert!(text.contains("200k"), "{text}");
        assert!(text.contains("▸"), "{text}");
        // The modal paints with the active theme's panel background.
        let pal = theme::current();
        assert_eq!(buf[(rect.x, rect.y)].bg, pal.panel);
        // Right-of-title top border cell keeps the border color.
        assert_eq!(buf[(rect.x + rect.width - 3, rect.y)].fg, pal.border);
        // The highlighted row is painted with the accent background.
        let accent_seen = (rect.y..rect.y + rect.height)
            .any(|y| (rect.x..rect.x + rect.width).any(|x| buf[(x, y)].bg == pal.accent));
        assert!(accent_seen, "selected row must use the accent background");
    }

    #[test]
    fn multi_select_space_toggles_and_enter_picks_the_highlighted_row() {
        let items = vec![
            PickerItem::new("a/one", "one"),
            PickerItem::new("b/two", "two"),
            PickerItem::new("c/three", "three"),
        ];
        let mut p = Picker::new("Scoped models", items).into_multi(&["b/two".to_string()]);
        assert!(p.is_multi());
        assert_eq!(p.checked_ids(), vec!["b/two".to_string()]);

        // Space toggles the highlighted row, not the filter.
        p.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(
            p.query, "",
            "space must not type into a multi-select filter"
        );
        assert_eq!(
            p.checked_ids(),
            vec!["a/one".to_string(), "b/two".to_string()]
        );

        p.handle_key(key(KeyCode::Down));
        p.handle_key(key(KeyCode::Char(' ')));
        assert!(
            !p.items[1].checked,
            "space on a checked row unchecks it: {:?}",
            p.checked_ids()
        );

        // The fuzzy filter still works and keeps the checklist state.
        for c in "three".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.visible.len(), 1);
        p.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(
            p.checked_ids(),
            vec!["a/one".to_string(), "c/three".to_string()]
        );
        // Confirming returns the highlighted row; the modal layer reads the
        // full checked set.
        let (out, _) = p.handle_key(key(KeyCode::Enter));
        assert_eq!(
            out,
            PickOutcome::Picked {
                id: "c/three".to_string(),
                label: "three".to_string()
            }
        );
        let (out, _) = p.handle_key(key(KeyCode::Esc));
        assert_eq!(out, PickOutcome::Cancelled);
    }

    #[test]
    fn multi_select_rows_draw_a_checkbox_column() {
        let items = vec![
            PickerItem::new("a/one", "one"),
            PickerItem::new("b/two", "two"),
        ];
        let p = Picker::new("Scoped models", items).into_multi(&["a/one".to_string()]);
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        let rect = draw_picker(&p, area, &mut buf);
        let mut text = String::new();
        for y in rect.y..rect.y + rect.height {
            for x in rect.x..rect.x + rect.width {
                text.push_str(buf[(x, y)].symbol());
            }
            text.push('\n');
        }
        assert!(text.contains("[x]"), "checked row missing: {text}");
        assert!(text.contains("[ ]"), "unchecked row missing: {text}");
        assert!(text.contains("1 checked"), "counter missing: {text}");
        let _ = theme::current();
    }

    #[test]
    fn single_select_space_still_types_into_the_filter() {
        let mut p = Picker::new("pick", items(&["alpha one", "beta"]));
        for c in "one".chars() {
            p.handle_key(key(KeyCode::Char(c)));
        }
        assert_eq!(p.query, "one");
        assert_eq!(p.visible.len(), 1);
        // A plain space in single-select mode is part of the query.
        p.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(p.query, "one ");
        assert!(!p.is_multi());
    }
}
