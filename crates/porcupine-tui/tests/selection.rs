//! Mouse selection and scrollbar geometry for the transcript pane.
//!
//! These tests build [`LineRef`] rows and [`Rect`] areas directly: the module
//! is pure geometry, so it is pinned here without rendering a terminal.

use porcupine_tui::draw::LineRef;
use porcupine_tui::selection::{
    clamp_to_area, is_scrollbar_col, line_selection_at, scrollbar_offset, scrollbar_thumb,
    word_selection_at, CellPos, TranscriptSelection,
};
use ratatui::layout::Rect;
use ratatui::style::Style;

/// A plain (single-style) transcript row.
fn line(text: &str) -> LineRef {
    LineRef {
        text: text.to_string(),
        style: Style::default(),
        spans: None,
    }
}

fn rows(texts: &[&str]) -> Vec<LineRef> {
    texts.iter().map(|t| line(t)).collect()
}

/// A finished selection between two absolute cells (no drag in progress).
fn sel(anchor: (u16, u16), focus: (u16, u16)) -> TranscriptSelection {
    TranscriptSelection {
        anchor,
        focus,
        dragging: false,
    }
}

// ---------------------------------------------------------------------------
// TranscriptSelection: state machine
// ---------------------------------------------------------------------------

#[test]
fn start_extend_finish_tracks_the_drag() {
    let mut s = TranscriptSelection::default();
    assert!(s.is_empty(), "a default selection selects nothing");
    assert!(!s.dragging);

    s.start(4, 2);
    assert!(s.dragging);
    assert_eq!(s.anchor, (4, 2));
    assert_eq!(s.focus, (4, 2));
    assert!(s.is_empty(), "a click without a drag selects one cell");

    s.extend(9, 2);
    assert!(s.dragging, "extending keeps the drag alive");
    assert_eq!(s.focus, (9, 2));
    assert!(!s.is_empty());

    s.finish();
    assert!(!s.dragging);
    assert_eq!(s.anchor, (4, 2), "finishing keeps the endpoints");
    assert_eq!(s.focus, (9, 2));

    s.clear();
    assert_eq!(s.anchor, (0, 0));
    assert_eq!(s.focus, (0, 0));
    assert!(!s.dragging);
    assert!(s.is_empty());
}

#[test]
fn starting_again_replaces_the_previous_selection() {
    let mut s = TranscriptSelection::default();
    s.start(1, 1);
    s.extend(8, 4);
    s.start(20, 7);
    assert_eq!(s.anchor, (20, 7));
    assert_eq!(s.focus, (20, 7));
    assert!(s.dragging);
}

#[test]
fn normalized_orders_tuples_in_row_major_order() {
    // Forward drag.
    assert_eq!(
        sel((2, 1), (7, 1)).normalized(),
        ((2, 1), (7, 1)),
        "left-to-right"
    );
    // Downwards drag.
    assert_eq!(
        sel((3, 1), (5, 4)).normalized(),
        ((3, 1), (5, 4)),
        "top-to-bottom"
    );
    // Reversed (up-left) drag normalizes to the same start/end.
    assert_eq!(
        sel((7, 1), (2, 1)).normalized(),
        ((2, 1), (7, 1)),
        "right-to-left"
    );
    assert_eq!(
        sel((5, 4), (3, 1)).normalized(),
        ((3, 1), (5, 4)),
        "bottom-to-top"
    );
    // Up-right drag: rows dominate the ordering.
    assert_eq!(
        sel((8, 5), (1, 2)).normalized(),
        ((1, 2), (8, 5)),
        "row wins over column"
    );
    // A single-cell selection is its own start and end.
    assert_eq!(sel((4, 4), (4, 4)).normalized(), ((4, 4), (4, 4)));
}

#[test]
fn is_empty_only_when_the_endpoints_coincide() {
    assert!(sel((3, 3), (3, 3)).is_empty());
    assert!(!sel((3, 3), (4, 3)).is_empty());
    assert!(!sel((3, 3), (3, 4)).is_empty());
    // Dragging state does not affect emptiness.
    let mut s = TranscriptSelection::default();
    s.start(1, 1);
    assert!(s.is_empty());
    s.extend(1, 2);
    assert!(!s.is_empty());
}

#[test]
fn contains_is_the_closed_row_major_range() {
    // Row-major order compares rows first, then columns: the anchor row is
    // covered from the anchor column to the row's right edge, the focus row
    // from the left edge through the focus column, and rows in between edge to
    // edge. This is exactly the region extract_text copies.
    let s = sel((2, 1), (5, 3));
    // The two endpoints are included.
    assert!(s.contains(2, 1), "anchor cell");
    assert!(s.contains(5, 3), "focus cell");
    // The anchor row runs from the anchor column all the way right: the row
    // continues past the focus column, so every cell from the anchor on is in.
    assert!(s.contains(3, 1));
    assert!(s.contains(5, 1));
    assert!(s.contains(100, 1), "the anchor row is open to the right");
    assert!(!s.contains(1, 1), "left of the anchor");
    // Rows strictly in between are covered edge to edge.
    assert!(s.contains(0, 2));
    assert!(s.contains(10, 2));
    assert!(s.contains(u16::MAX, 2));
    // The focus row runs from the left edge up to and including the focus.
    assert!(s.contains(0, 3));
    assert!(s.contains(5, 3));
    assert!(!s.contains(6, 3), "right of the focus on the focus row");
    // Rows outside the selection are never covered.
    assert!(!s.contains(2, 0), "the row above the anchor");
    assert!(!s.contains(2, 4), "the row below the focus");
}

#[test]
fn contains_agrees_with_a_reversed_drag() {
    let forward = sel((2, 1), (5, 3));
    let reversed = sel((5, 3), (2, 1));
    for row in 0..=4u16 {
        for col in 0..=8u16 {
            assert_eq!(
                forward.contains(col, row),
                reversed.contains(col, row),
                "drag direction must not change the highlighted cells at ({col}, {row})"
            );
        }
    }
}

#[test]
fn contains_matches_the_extracted_region_cell_for_cell() {
    // The drawn highlight and the copied text must describe the same cells:
    // every cell `contains` reports inside the selection contributes its glyph.
    let area = Rect::new(0, 0, 8, 3);
    let lines = rows(&["abcdefgh", "abcdefgh", "abcdefgh"]);
    let s = sel((2, 0), (4, 2));
    let text = s.extract_text(&lines, area);
    assert_eq!(text, "cdefgh\nabcdefgh\nabcde");
    let expected_rows: Vec<&str> = text.split('\n').collect();
    for (row, expected) in expected_rows.iter().enumerate() {
        let drawn: String = (0..8u16)
            .filter(|col| s.contains(*col, row as u16))
            .map(|col| lines[row].text.as_bytes()[col as usize] as char)
            .collect();
        assert_eq!(&drawn, expected, "row {row} highlight must equal its text");
    }
}

// ---------------------------------------------------------------------------
// extract_text
// ---------------------------------------------------------------------------

#[test]
fn single_row_partial_extraction_is_end_inclusive() {
    let area = Rect::new(0, 0, 20, 3);
    let lines = rows(&["hello world", "second row", "third row"]);
    // 'h' is column 0, 'o' is column 4.
    let s = sel((0, 0), (4, 0));
    assert_eq!(s.extract_text(&lines, area), "hello");
    // Extending to the 'w' keeps the space between the words.
    assert_eq!(sel((0, 0), (6, 0)).extract_text(&lines, area), "hello w");
    // A single mid-row range.
    assert_eq!(sel((6, 0), (10, 0)).extract_text(&lines, area), "world");
}

#[test]
fn reversed_drag_extracts_the_same_text() {
    let area = Rect::new(0, 0, 20, 3);
    let lines = rows(&["hello world", "second row", "third row"]);
    assert_eq!(sel((4, 0), (0, 0)).extract_text(&lines, area), "hello");
    assert_eq!(
        sel((4, 0), (0, 0)).extract_text(&lines, area),
        sel((0, 0), (4, 0)).extract_text(&lines, area)
    );
}

#[test]
fn a_zero_length_selection_extracts_nothing() {
    let area = Rect::new(0, 0, 20, 3);
    let lines = rows(&["hello world", "second row", "third row"]);
    assert_eq!(sel((3, 1), (3, 1)).extract_text(&lines, area), "");
    // Even when the anchor is outside the area, start == end is empty.
    assert_eq!(sel((90, 90), (90, 90)).extract_text(&lines, area), "");
}

#[test]
fn a_selection_wholly_outside_the_area_extracts_nothing() {
    // Area starts at column 5 / row 3; the selection lives at the origin.
    let area = Rect::new(5, 3, 20, 3);
    let lines = rows(&["hello world", "second row", "third row"]);
    assert_eq!(sel((0, 0), (4, 0)).extract_text(&lines, area), "");
    // Below the area as well.
    assert_eq!(sel((6, 20), (9, 20)).extract_text(&lines, area), "");
    // Zero-sized areas are always empty.
    assert_eq!(
        sel((0, 0), (4, 0)).extract_text(&lines, Rect::new(0, 0, 0, 3)),
        ""
    );
    assert_eq!(
        sel((0, 0), (4, 0)).extract_text(&lines, Rect::new(0, 0, 20, 0)),
        ""
    );
}

#[test]
fn area_offset_is_honoured() {
    // Text starts at column 5, and line 0 lives on screen row 3.
    let area = Rect::new(5, 3, 12, 2);
    let lines = rows(&["hello world", "second row"]);
    // "hello" occupies columns 5..=9 on row 3.
    assert_eq!(sel((5, 3), (9, 3)).extract_text(&lines, area), "hello");
    // Doubling the offset must not accidentally select anything.
    assert_eq!(sel((0, 0), (4, 0)).extract_text(&lines, area), "");
    // Second visible row is screen row 4.
    assert_eq!(sel((5, 4), (10, 4)).extract_text(&lines, area), "second");
    // Multi-row across the offset: row 3 from column 7 to its right edge,
    // row 4 from its left edge up to and including column 8 ("seco").
    assert_eq!(
        sel((7, 3), (8, 4)).extract_text(&lines, area),
        "llo world\nseco"
    );
}

#[test]
fn multi_row_selection_takes_partial_first_and_last_rows() {
    let area = Rect::new(0, 0, 20, 3);
    let lines = rows(&["hello world", "second row", "third row"]);
    // The anchor row runs from column 6 to the row's right edge ("world"),
    // the middle row is taken whole, and the focus row runs up to column 5.
    let s = sel((6, 0), (5, 2));
    assert_eq!(s.extract_text(&lines, area), "world\nsecond row\nthird");
    // A two-row span includes both partial rows.
    assert_eq!(
        sel((2, 0), (3, 1)).extract_text(&lines, area),
        "llo world\nseco"
    );
}

#[test]
fn short_lines_are_clipped_without_panicking() {
    let area = Rect::new(0, 0, 20, 3);
    let lines = rows(&["hi", "", "hello world"]);
    // The first row is shorter than the requested columns: it contributes only
    // the characters it has, and the empty row contributes an empty line.
    let s = sel((10, 0), (4, 2));
    assert_eq!(s.extract_text(&lines, area), "\n\nhello");
    // Selecting only inside the empty row yields an empty string.
    assert_eq!(sel((0, 1), (5, 1)).extract_text(&lines, area), "");
    // The focus row is past the visible area: the endpoints clamp to the last
    // row and third column of the area, so the selection covers everything
    // visible from the anchor cell down to (3, 2).
    let s = sel((0, 0), (3, 9));
    assert_eq!(s.extract_text(&lines, area), "hi\n\nhell");
}

#[test]
fn trailing_whitespace_is_trimmed_per_row() {
    let area = Rect::new(0, 0, 20, 2);
    let lines = rows(&["hello   ", "  spaced  "]);
    assert_eq!(sel((0, 0), (7, 0)).extract_text(&lines, area), "hello");
    // A multi-row span takes the anchor row to its right edge (the padding is
    // trimmed off) and the focus row through its end column.
    assert_eq!(
        sel((0, 0), (9, 1)).extract_text(&lines, area),
        "hello\n  spaced"
    );
    // Leading whitespace is preserved.
    assert_eq!(sel((0, 1), (9, 1)).extract_text(&lines, area), "  spaced");
}

#[test]
fn text_overflowing_the_area_is_clipped() {
    let area = Rect::new(0, 0, 6, 2);
    let lines = rows(&["hello world", "second row"]);
    // Only the first six columns are visible, so a drag to the far right is
    // clamped to the right edge of the area (trailing blanks are trimmed).
    assert_eq!(sel((0, 0), (50, 0)).extract_text(&lines, area), "hello");
    assert_eq!(
        sel((0, 0), (50, 1)).extract_text(&lines, area),
        "hello\nsecond"
    );
}

#[test]
fn wide_glyphs_are_never_split() {
    let area = Rect::new(0, 0, 10, 1);
    // '你' and '好' are two cells wide: cols 0-1 and 2-3.
    let lines = rows(&["a\u{4f60}\u{597d}b"]);
    assert_eq!(sel((0, 0), (0, 0)).extract_text(&lines, area), "");
    assert_eq!(sel((0, 0), (1, 0)).extract_text(&lines, area), "a\u{4f60}");
    // Ending on the trailing half of '好' still yields the whole glyph.
    assert_eq!(
        sel((0, 0), (3, 0)).extract_text(&lines, area),
        "a\u{4f60}\u{597d}"
    );
    // Display columns: a=0, \u{4f60}=1-2, \u{597d}=3-4, b=5.
    assert_eq!(
        sel((0, 0), (5, 0)).extract_text(&lines, area),
        "a\u{4f60}\u{597d}b"
    );
    // Ending on the trailing half of a wide glyph still keeps the whole glyph.
    assert_eq!(
        sel((0, 0), (4, 0)).extract_text(&lines, area),
        "a\u{4f60}\u{597d}"
    );
    // Starting inside a wide glyph snaps back to that glyph's leading cell.
    assert_eq!(sel((2, 0), (5, 0)).extract_text(&lines, area), "\u{597d}b");
    // A wide glyph that would overflow the area is dropped entirely.
    let narrow = Rect::new(0, 0, 2, 1);
    let lines = rows(&["a\u{4f60}"]);
    assert_eq!(sel((0, 0), (1, 0)).extract_text(&lines, narrow), "a");
}

#[test]
fn combining_marks_ride_along_with_their_glyph() {
    let area = Rect::new(0, 0, 10, 1);
    // "e" + COMBINING ACUTE ACCENT renders in a single cell.
    let lines = rows(&["re\u{301}sume\u{301}"]);
    assert_eq!(
        sel((0, 0), (5, 0)).extract_text(&lines, area),
        "re\u{301}sume\u{301}"
    );
    // Display columns: r=0, e\u{301}=1, s=2, u=3, m=4, e\u{301}=5.
    assert_eq!(
        sel((2, 0), (5, 0)).extract_text(&lines, area),
        "sume\u{301}"
    );
    // A range that stops before the final glyph drops its accent too.
    assert_eq!(sel((2, 0), (4, 0)).extract_text(&lines, area), "sum");
}

#[test]
fn embedded_control_characters_are_flattened() {
    let area = Rect::new(0, 0, 20, 1);
    let lines = rows(&["a\tb\nc"]);
    let text = sel((0, 0), (4, 0)).extract_text(&lines, area);
    assert_eq!(text, "a b c");
    assert!(
        !text.contains('\n'),
        "one visual row must not emit a newline"
    );
}

// ---------------------------------------------------------------------------
// word_selection_at
// ---------------------------------------------------------------------------

#[test]
fn word_selection_covers_identifiers_and_paths() {
    let area = Rect::new(0, 0, 40, 2);
    //            0123456789012345678901234567890123456789
    let lines = rows(&["let foo_bar = src/main.rs:12 ok", "second row"]);
    // Inside the identifier.
    let w = word_selection_at(&lines, area, 6, 0).expect("identifier");
    assert_eq!(w.extract_text(&lines, area), "foo_bar");
    assert_eq!(w.anchor, (4, 0), "word starts at 'f'");
    assert_eq!(w.focus, (10, 0), "word ends at 'r'");
    assert!(!w.dragging, "double-click produces a finished selection");
    // Clicking either edge of the word selects the same run.
    assert_eq!(
        word_selection_at(&lines, area, 4, 0).map(|s| s.normalized()),
        Some(((4, 0), (10, 0)))
    );
    assert_eq!(
        word_selection_at(&lines, area, 10, 0).map(|s| s.normalized()),
        Some(((4, 0), (10, 0)))
    );
    // A dotted path with a slash and a line number is one word.
    let w = word_selection_at(&lines, area, 20, 0).expect("path");
    assert_eq!(w.extract_text(&lines, area), "src/main.rs:12");
}

#[test]
fn word_selection_stops_at_punctuation_boundaries() {
    let area = Rect::new(0, 0, 40, 1);
    let lines = rows(&["(alpha,beta;gamma)"]);
    //       0         1         2
    //       0123456789012345678901
    assert_eq!(
        word_selection_at(&lines, area, 1, 0).map(|s| s.extract_text(&lines, area)),
        Some("alpha".to_string()),
        "'(' is a boundary"
    );
    assert_eq!(
        word_selection_at(&lines, area, 7, 0).map(|s| s.extract_text(&lines, area)),
        Some("beta".to_string()),
        "',' is a boundary"
    );
    assert_eq!(
        word_selection_at(&lines, area, 12, 0).map(|s| s.extract_text(&lines, area)),
        Some("gamma".to_string()),
        "';' is a boundary"
    );
    // A dot joins the two sides into one word.
    let lines = rows(&["alpha.beta"]);
    assert_eq!(
        word_selection_at(&lines, area, 1, 0).map(|s| s.extract_text(&lines, area)),
        Some("alpha.beta".to_string())
    );
}

#[test]
fn word_selection_is_none_on_whitespace_and_outside_the_text() {
    let area = Rect::new(0, 0, 20, 2);
    let lines = rows(&["hello world", "second row"]);
    // The space between the words.
    assert!(word_selection_at(&lines, area, 5, 0).is_none());
    // Past the end of the row's text.
    assert!(word_selection_at(&lines, area, 12, 0).is_none());
    // Outside the area's columns.
    assert!(word_selection_at(&lines, area, 25, 0).is_none());
    // Outside the area's rows.
    assert!(word_selection_at(&lines, area, 0, 5).is_none());
    // An empty row has no word.
    let empty = rows(&[""]);
    assert!(word_selection_at(&empty, area, 0, 0).is_none());
}

#[test]
fn word_selection_respects_the_area_offset() {
    let area = Rect::new(5, 2, 12, 2);
    let lines = rows(&["hello world", "second row"]);
    // "hello" starts at screen column 5 on screen row 2.
    let w = word_selection_at(&lines, area, 7, 2).expect("word under the offset area");
    assert_eq!(w.extract_text(&lines, area), "hello");
    assert_eq!(w.anchor, (5, 2));
    assert_eq!(w.focus, (9, 2));
    // A column inside the area but left of the area's first text cell.
    assert!(word_selection_at(&lines, area, 4, 2).is_none());
}

// ---------------------------------------------------------------------------
// line_selection_at
// ---------------------------------------------------------------------------

#[test]
fn line_selection_covers_the_whole_visual_row() {
    let area = Rect::new(0, 0, 20, 2);
    let lines = rows(&["hello world", "second row"]);
    let l = line_selection_at(&lines, area, 3, 0).expect("row 0");
    assert!(!l.dragging, "triple-click produces a finished selection");
    assert_eq!(l.anchor, (0, 0));
    assert_eq!(l.focus, (10, 0), "ends on the last visible glyph");
    assert_eq!(l.extract_text(&lines, area), "hello world");
    // Clicking the far right of the row selects the same span.
    let l2 = line_selection_at(&lines, area, 19, 0).expect("row 0 far right");
    assert_eq!(l2.normalized(), l.normalized());
    assert_eq!(l2.extract_text(&lines, area), "hello world");
    // Row 1 is a separate visual line.
    let l3 = line_selection_at(&lines, area, 0, 1).expect("row 1");
    assert_eq!(l3.extract_text(&lines, area), "second row");
}

#[test]
fn line_selection_trims_trailing_whitespace_and_clips_overflow() {
    let area = Rect::new(0, 0, 8, 1);
    let lines = rows(&["hello   "]);
    let l = line_selection_at(&lines, area, 0, 0).expect("padded row");
    assert_eq!(l.extract_text(&lines, area), "hello");

    // Text wider than the area is clipped to the area.
    let wide = rows(&["hello world"]);
    let l = line_selection_at(&wide, area, 2, 0).expect("overflowing row");
    assert_eq!(l.focus, (7, 0), "the row ends at the area's last column");
    assert_eq!(l.extract_text(&wide, area), "hello wo");
}

#[test]
fn line_selection_accounts_for_wide_glyphs() {
    let area = Rect::new(0, 0, 10, 1);
    let lines = rows(&["\u{4f60}\u{597d}"]);
    let l = line_selection_at(&lines, area, 0, 0).expect("wide row");
    // Two wide glyphs occupy columns 0..=3.
    assert_eq!(l.anchor, (0, 0));
    assert_eq!(l.focus, (3, 0));
    assert_eq!(l.extract_text(&lines, area), "\u{4f60}\u{597d}");
}

#[test]
fn line_selection_is_none_outside_the_area_or_for_empty_rows() {
    let area = Rect::new(0, 0, 20, 2);
    let lines = rows(&["hello", ""]);
    assert!(
        line_selection_at(&lines, area, 0, 2).is_none(),
        "below the area"
    );
    assert!(line_selection_at(&lines, area, 0, 9).is_none(), "far below");
    assert!(line_selection_at(&lines, area, 0, 1).is_none(), "empty row");
    // No rendered lines at all.
    let none: Vec<LineRef> = Vec::new();
    assert!(line_selection_at(&none, area, 0, 0).is_none());
}

#[test]
fn line_selection_covers_cells_that_contains_agrees_with() {
    let area = Rect::new(0, 0, 12, 1);
    let lines = rows(&["hello world"]);
    let l = line_selection_at(&lines, area, 0, 0).expect("row");
    assert_eq!(l.extract_text(&lines, area), "hello world");
    for col in 0..=10u16 {
        assert!(l.contains(col, 0), "col {col} is inside the line selection");
    }
    assert!(
        !l.contains(11, 0),
        "the trailing blank cell is not selected"
    );
}

// ---------------------------------------------------------------------------
// is_scrollbar_col
// ---------------------------------------------------------------------------

#[test]
fn scrollbar_column_is_the_rightmost_column_when_scrolling_exists() {
    let area = Rect::new(0, 0, 20, 10);
    assert!(!is_scrollbar_col(area, 19, 0), "no overflow, no gutter");
    assert!(
        is_scrollbar_col(area, 19, 1),
        "one line of overflow is enough"
    );
    assert!(is_scrollbar_col(area, 19, 400));
    for col in 0..19u16 {
        assert!(!is_scrollbar_col(area, col, 400), "col {col} is content");
    }
    assert!(!is_scrollbar_col(area, 20, 400), "one past the right edge");
}

#[test]
fn scrollbar_column_follows_the_area_offset() {
    // Area columns 5..=24 -> the gutter is column 24.
    let area = Rect::new(5, 3, 20, 10);
    assert!(is_scrollbar_col(area, 24, 7));
    assert!(!is_scrollbar_col(area, 23, 7));
    assert!(
        !is_scrollbar_col(area, 19, 7),
        "the old origin column is content now"
    );
    assert!(!is_scrollbar_col(area, 25, 7));
}

#[test]
fn scrollbar_column_is_false_for_degenerate_areas() {
    let zero_width = Rect::new(0, 0, 0, 10);
    assert!(!is_scrollbar_col(zero_width, 0, 100));
    let zero_height = Rect::new(0, 0, 20, 0);
    assert!(
        is_scrollbar_col(zero_height, 19, 100),
        "only the column is tested"
    );
    assert!(!is_scrollbar_col(zero_height, 0, 0));
}

// ---------------------------------------------------------------------------
// scrollbar_offset
// ---------------------------------------------------------------------------

#[test]
fn scrollbar_offset_maps_top_to_oldest_and_bottom_to_tail() {
    let area = Rect::new(0, 0, 20, 10); // rows 0..=9
    assert_eq!(scrollbar_offset(area, 0, 100), 100, "top row is the oldest");
    assert_eq!(scrollbar_offset(area, 9, 100), 0, "bottom row is the tail");
    // Halfway down is halfway back.
    let mid = scrollbar_offset(area, 4, 100);
    assert!((55..=56).contains(&mid), "midpoint was {mid}");
}

#[test]
fn scrollbar_offset_is_monotonically_decreasing_with_the_row() {
    let area = Rect::new(0, 4, 30, 12); // rows 4..=15
    let mut previous = usize::MAX;
    for row in area.y..area.bottom() {
        let off = scrollbar_offset(area, row, 137);
        assert!(
            off <= previous,
            "row {row} jumped up from {previous} to {off}"
        );
        assert!(off <= 137, "offset {off} exceeds max_scroll");
        previous = off;
    }
    assert_eq!(previous, 0, "the last row lands on the tail");
}

#[test]
fn scrollbar_offset_clamps_out_of_range_rows() {
    let area = Rect::new(0, 4, 30, 12); // rows 4..=15
    assert_eq!(
        scrollbar_offset(area, 0, 50),
        50,
        "a row above the track clamps to the oldest end"
    );
    assert_eq!(
        scrollbar_offset(area, 500, 50),
        0,
        "a row below the track clamps to the tail"
    );
    assert_eq!(
        scrollbar_offset(area, area.y, 50),
        scrollbar_offset(area, 0, 50),
        "both clamp to the same top offset"
    );
    assert_eq!(
        scrollbar_offset(area, area.bottom() - 1, 50),
        scrollbar_offset(area, 500, 50)
    );
}

#[test]
fn scrollbar_offset_handles_degenerate_tracks() {
    // Single-row track.
    let one = Rect::new(0, 0, 20, 1);
    assert_eq!(scrollbar_offset(one, 0, 100), 0);
    // Zero-height track.
    let zero = Rect::new(0, 0, 20, 0);
    assert_eq!(scrollbar_offset(zero, 0, 100), 0);
    // Nothing to scroll: every row is the tail.
    let area = Rect::new(0, 0, 20, 10);
    for row in 0..10u16 {
        assert_eq!(scrollbar_offset(area, row, 0), 0);
    }
}

#[test]
fn scrollbar_offset_never_exceeds_max_scroll_for_small_scroll_ranges() {
    let area = Rect::new(0, 0, 20, 30);
    for max_scroll in [1usize, 2, 3, 7, 100] {
        for row in 0..30u16 {
            let off = scrollbar_offset(area, row, max_scroll);
            assert!(off <= max_scroll, "{off} > {max_scroll} at row {row}");
        }
    }
}

// ---------------------------------------------------------------------------
// scrollbar_thumb
// ---------------------------------------------------------------------------

#[test]
fn thumb_is_none_when_nothing_overflows() {
    let area = Rect::new(2, 1, 20, 10);
    assert!(
        scrollbar_thumb(area, 0, 10, 0).is_none(),
        "empty transcript"
    );
    assert!(
        scrollbar_thumb(area, 10, 10, 0).is_none(),
        "exactly one page"
    );
    assert!(
        scrollbar_thumb(area, 4, 10, 0).is_none(),
        "shorter than a page"
    );
    assert!(scrollbar_thumb(area, 100, 0, 0).is_none(), "zero viewport");
    assert!(
        scrollbar_thumb(Rect::new(0, 0, 20, 0), 100, 10, 0).is_none(),
        "zero height"
    );
    assert!(
        scrollbar_thumb(Rect::new(0, 0, 0, 10), 100, 10, 0).is_none(),
        "zero width"
    );
}

#[test]
fn thumb_sits_at_the_bottom_at_the_tail_and_the_top_when_scrolled() {
    let area = Rect::new(0, 2, 20, 10); // rows 2..=11
    let total = 40;
    let viewport = 10;
    let max_scroll = total - viewport;

    let (top, bottom) = scrollbar_thumb(area, total, viewport, 0).expect("tail thumb");
    assert_eq!(bottom, 11, "scroll == 0 pins the thumb to the bottom row");
    assert!(
        top >= area.y && top <= bottom,
        "thumb {top}..={bottom} inside the area"
    );
    // 10 of 40 lines in a 10-row pane -> a 3-row thumb.
    assert_eq!(bottom - top + 1, 3);

    let (top_max, bottom_max) =
        scrollbar_thumb(area, total, viewport, max_scroll).expect("top thumb");
    assert_eq!(top_max, area.y, "max scroll pins the thumb to the top row");
    assert_eq!(bottom_max - top_max + 1, 3, "the thumb keeps its height");
    assert!(bottom_max <= 11, "thumb inside the area");
}

#[test]
fn thumb_stays_inside_the_area_and_is_monotonic() {
    let area = Rect::new(0, 5, 20, 12); // rows 5..=16
    let total = 300;
    let viewport = 12;
    let max_scroll = total - viewport;
    let mut previous_top = u16::MAX;
    for scroll in 0..=max_scroll {
        let (top, bottom) = scrollbar_thumb(area, total, viewport, scroll).expect("thumb");
        assert!(
            top >= area.y,
            "thumb top {top} above the area at scroll {scroll}"
        );
        assert!(
            bottom < area.bottom(),
            "thumb bottom {bottom} below the area at scroll {scroll}"
        );
        assert!(bottom >= top, "inverted thumb {top}..={bottom}");
        assert!(
            top <= previous_top,
            "thumb moved down while scrolling up at scroll {scroll}"
        );
        previous_top = top;
    }
    assert_eq!(previous_top, area.y, "the max scroll ends at the top row");
}

#[test]
fn thumb_is_at_least_one_row_tall() {
    // A very long transcript must still show a visible thumb.
    let area = Rect::new(0, 0, 20, 10);
    for total in [11usize, 50, 1_000, 100_000] {
        let (top, bottom) = scrollbar_thumb(area, total, 10, 0).expect("thumb");
        assert!(bottom >= top, "thumb collapsed for {total} lines");
        assert_eq!(bottom, 9, "still pinned to the bottom");
        assert!(
            bottom - top + 1 >= 1,
            "thumb height must be at least one row"
        );
        assert!(top >= area.y, "thumb must stay inside the area");
    }
}

#[test]
fn thumb_is_clamped_when_the_scroll_offset_is_out_of_range() {
    let area = Rect::new(0, 0, 20, 10);
    let clamped = scrollbar_thumb(area, 40, 10, 30).expect("clamped thumb");
    let at_max = scrollbar_thumb(area, 40, 10, 30).expect("max thumb");
    assert_eq!(clamped, at_max);
    assert_eq!(clamped.0, 0, "an over-scrolled offset sits at the top");
}

#[test]
fn thumb_round_trips_against_scrollbar_offset() {
    // Clicking the centre row of the thumb should map back near its scroll.
    let area = Rect::new(0, 0, 20, 10);
    let total = 60;
    let viewport = 10;
    let max_scroll = total - viewport;
    let (top, bottom) = scrollbar_thumb(area, total, viewport, max_scroll / 2).expect("thumb");
    let mid_row = top + (bottom - top) / 2;
    let mapped = scrollbar_offset(area, mid_row, max_scroll);
    let tolerance = max_scroll / 10;
    assert!(
        mapped.abs_diff(max_scroll / 2) <= tolerance,
        "gutter row {mid_row} mapped to {mapped}, expected ~{}",
        max_scroll / 2
    );
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

#[test]
fn clamp_to_area_pins_outside_points_to_the_edges() {
    let area = Rect::new(5, 3, 10, 4); // cols 5..=14, rows 3..=6
    assert_eq!(clamp_to_area((7, 4), area), (7, 4), "inside is unchanged");
    assert_eq!(
        clamp_to_area((0, 0), area),
        (5, 3),
        "clamped to the top-left"
    );
    assert_eq!(
        clamp_to_area((99, 99), area),
        (14, 6),
        "clamped to the bottom-right"
    );
    assert_eq!(clamp_to_area((5, 6), area), (5, 6), "the corner is inside");
}

#[test]
fn cell_pos_round_trips_with_the_tuple_form() {
    let pos = CellPos::new(3, 7);
    assert_eq!(pos.col, 3);
    assert_eq!(pos.row, 7);
    assert_eq!(pos.as_tuple(), (3, 7));
    assert_eq!(CellPos::from_tuple((3, 7)), pos);
    assert_eq!(CellPos::default(), CellPos::new(0, 0));
}

#[test]
fn display_width_matches_terminal_cells() {
    use porcupine_tui::selection::display_width;
    assert_eq!(display_width("hello"), 5);
    assert_eq!(
        display_width("\u{4f60}\u{597d}"),
        4,
        "wide glyphs take two cells"
    );
    assert_eq!(display_width("e\u{301}"), 1, "combining marks take none");
}

#[test]
fn spans_backed_lines_extract_their_concatenated_text() {
    use porcupine_tui::markdown::Span;
    let area = Rect::new(0, 0, 30, 1);
    let line = LineRef::from_md(vec![
        Span {
            text: "bold".to_string(),
            style: Style::default(),
        },
        Span {
            text: " and ".to_string(),
            style: Style::default(),
        },
        Span {
            text: "plain".to_string(),
            style: Style::default(),
        },
    ]);
    let lines = vec![line];
    assert_eq!(
        sel((0, 0), (13, 0)).extract_text(&lines, area),
        "bold and plain"
    );
    let w = word_selection_at(&lines, area, 9, 0).expect("word in a span row");
    assert_eq!(w.extract_text(&lines, area), "plain");
}
