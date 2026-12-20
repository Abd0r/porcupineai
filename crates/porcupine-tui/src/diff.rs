//! Unified-diff detection & styling for tool output.
//!
//! Tool results frequently carry a unified diff (`git diff`, `cargo` patch
//! output, agent edits). [`render_diff`] colors those lines the way a review
//! pane does: additions green, removals red, hunk headers secondary, context
//! muted. Detection is intentionally strict — prose that merely happens to
//! contain `+` or `-` must never be mistaken for a diff, so a real hunk header
//! or a `---`/`+++` file-header pair is required.

use crate::textwrap;
use crate::theme;
use ratatui::style::{Modifier, Style};

/// A styled run of text inside one wrapped diff row.
pub type Span = (String, Style);

/// One wrapped row: spans laid out left-to-right.
pub type Row = Vec<Span>;

/// Classification of a single diff line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// `--- a/path` / `+++ b/path` file header.
    FileHeader,
    /// `@@ -1,4 +1,5 @@` hunk header.
    Hunk,
    /// `+added`
    Added,
    /// `-removed`
    Removed,
    /// ` unchanged`
    Context,
    /// `diff --git`, `index …`, `\ No newline at end of file`.
    Meta,
}

impl LineKind {
    /// Foreground/background style for this line kind, from the active theme.
    pub fn style(self) -> Style {
        let pal = theme::current();
        match self {
            LineKind::Added => Style::new().fg(pal.success).bg(pal.bg),
            LineKind::Removed => Style::new().fg(pal.error).bg(pal.bg),
            LineKind::Hunk => Style::new().fg(pal.secondary).bg(pal.bg),
            LineKind::Context => Style::new().fg(pal.muted).bg(pal.bg),
            LineKind::FileHeader => Style::new()
                .fg(pal.secondary)
                .bg(pal.bg)
                .add_modifier(Modifier::BOLD),
            LineKind::Meta => Style::new()
                .fg(pal.muted)
                .bg(pal.bg)
                .add_modifier(Modifier::ITALIC),
        }
    }
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// True when `text` contains a unified diff (hunk header or file header).
pub fn looks_like_diff(text: &str) -> bool {
    if text.trim().is_empty() {
        return false;
    }
    let mut saw_hunk = false;
    let mut saw_minus = false;
    let mut saw_plus = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if is_hunk_header(line) {
            saw_hunk = true;
            break;
        }
        if line.starts_with("--- ") {
            saw_minus = true;
        }
        if line.starts_with("+++ ") && (saw_minus || looks_like_path_header(line)) {
            saw_plus = true;
        }
        if saw_minus && saw_plus {
            break;
        }
    }
    saw_hunk || (saw_minus && saw_plus)
}

/// `@@ -old +new @@ optional`
fn is_hunk_header(line: &str) -> bool {
    let t = line.trim_start();
    let Some(rest) = t.strip_prefix("@@") else {
        return false;
    };
    // `@@ -1,4 +1,5 @@`
    let body = rest.trim_start_matches('@');
    let has_minus = body.contains('-');
    let has_plus = body.contains('+');
    has_minus && has_plus && (t.ends_with("@@") || t.contains("@@ "))
}

/// `+++ b/path` / `--- a/path` — a diff file header names a path, not prose.
fn looks_like_path_header(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("+++ ") else {
        return false;
    };
    let p = rest.trim();
    p.starts_with("b/") || p.starts_with("a/") || p == "/dev/null" || !p.contains(' ')
}

/// Classify one line of diff output.
pub fn line_kind(line: &str) -> LineKind {
    let line = line.trim_end_matches('\r');
    if is_hunk_header(line) {
        return LineKind::Hunk;
    }
    if line.starts_with("--- ") {
        return LineKind::FileHeader;
    }
    if line.starts_with("+++ ") {
        return LineKind::FileHeader;
    }
    let t = line.trim_start();
    if t.starts_with("diff --git") || t.starts_with("index ") || t.starts_with("\\ No newline") {
        return LineKind::Meta;
    }
    if line.starts_with('+') {
        return LineKind::Added;
    }
    if line.starts_with('-') {
        return LineKind::Removed;
    }
    LineKind::Context
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Render diff `text` into wrapped, colored rows that fit `width` cells.
///
/// Returns an empty vector for empty input. When `text` does not look like a
/// diff the caller should fall back to plain tool rendering; this function
/// still returns correctly styled context lines so it is always safe to call.
pub fn render_diff(text: &str, width: usize) -> Vec<Row> {
    let width = width.max(4);
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut out: Vec<Row> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let kind = line_kind(line);
        let style = kind.style();
        let glyph = match kind {
            LineKind::Added => "+",
            LineKind::Removed => "-",
            LineKind::FileHeader => "",
            LineKind::Hunk => "",
            LineKind::Meta => "",
            LineKind::Context => "",
        };
        let body = if glyph.is_empty() {
            line.to_string()
        } else {
            // Keep the sign column and put the diff body after it.
            format!("{glyph}{}", &line[1.min(line.len())..])
        };
        let rows = wrap_line(&body, style, width);
        for mut row in rows {
            if !glyph.is_empty() && row.is_empty() {
                row.push((glyph.to_string(), style));
            }
            out.push(row);
        }
    }
    out
}

/// Word-wrap one diff line into styled rows of at most `width` cells.
///
/// Spaces are preserved inside each style run (so indentation survives) and
/// are only dropped at a row boundary, where they would be invisible anyway.
fn wrap_line(line: &str, style: Style, width: usize) -> Vec<Row> {
    let flat = line.replace('\t', "    ");
    // Split into alternating runs of spaces / non-spaces, keeping both.
    let mut chunks: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_space: Option<bool> = None;
    for c in flat.chars() {
        let is_space = c == ' ';
        if cur_space.map(|s| s != is_space).unwrap_or(false) && !cur.is_empty() {
            chunks.push(std::mem::take(&mut cur));
        }
        cur_space = Some(is_space);
        cur.push(c);
    }
    if !cur.is_empty() {
        chunks.push(cur);
    }

    let mut rows: Vec<Row> = Vec::new();
    let mut row: Row = Vec::new();
    let mut used = 0usize;
    for chunk in chunks {
        let w = textwrap::width(&chunk);
        if w == 0 {
            continue;
        }
        if used > 0 && used + w > width {
            rows.push(std::mem::take(&mut row));
            used = 0;
        }
        if w > width {
            // Overlong token: hard-break so every row always fits.
            for c in chunk.chars() {
                let cw = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
                if used > 0 && used + cw > width {
                    rows.push(std::mem::take(&mut row));
                    used = 0;
                }
                if c == ' ' && used == 0 {
                    continue; // never start a row with blank space
                }
                row.push((c.to_string(), style));
                used += cw;
            }
            continue;
        }
        row.push((chunk, style));
        used += w;
    }
    if !row.is_empty() {
        rows.push(row);
    }
    if rows.is_empty() {
        rows.push(Vec::new());
    }
    // Merge adjacent same-style spans so rows stay cheap to blit.
    for row in &mut rows {
        let mut merged: Row = Vec::with_capacity(row.len());
        for (text, st) in row.drain(..) {
            if let Some(last) = merged.last_mut() {
                if last.1 == st {
                    last.0.push_str(&text);
                    continue;
                }
            }
            merged.push((text, st));
        }
        *row = merged;
    }
    rows
}

/// Text of one row with styling dropped.
pub fn row_text(row: &[Span]) -> String {
    row.iter().map(|(s, _)| s.as_str()).collect()
}

/// Display width of a row in cells.
pub fn row_width(row: &[Span]) -> usize {
    row.iter().map(|(s, _)| textwrap::width(s)).sum()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "diff --git a/src/main.rs b/src/main.rs\n\
index 1111111..2222222 100644\n\
--- a/src/main.rs\n\
+++ b/src/main.rs\n\
@@ -1,3 +1,4 @@\n\
 fn main() {\n\
-    println!(\"old\");\n\
+    println!(\"new\");\n\
+    let x = 1;\n\
 }\n";

    fn pal() -> theme::Palette {
        theme::current()
    }

    fn all_text(rows: &[Row]) -> String {
        rows.iter()
            .map(|r| row_text(r))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn detects_a_unified_diff() {
        assert!(looks_like_diff(SAMPLE));
        assert!(looks_like_diff("@@ -1,2 +1,2 @@\n a\n-b\n+c\n"));
        assert!(looks_like_diff("--- a/x.rs\n+++ b/x.rs\n"));
    }

    #[test]
    fn prose_containing_plus_or_minus_is_not_a_diff() {
        assert!(!looks_like_diff(""));
        assert!(!looks_like_diff("   \n  \n"));
        assert!(!looks_like_diff("use the a + b formula for this"));
        assert!(!looks_like_diff(
            "just a normal sentence about - and + signs"
        ));
        assert!(!looks_like_diff("1 + 1 = 2\n2 - 1 = 1"));
        // A bare `---` ruler or a markdown list is not a diff.
        assert!(!looks_like_diff("---\ntitle\n---"));
        assert!(!looks_like_diff("- first item\n- second item"));
        assert!(!looks_like_diff("+++ that was a nice idea"));
    }

    #[test]
    fn classifies_each_line_kind() {
        assert_eq!(line_kind("@@ -1,3 +1,4 @@"), LineKind::Hunk);
        assert_eq!(line_kind("--- a/src/main.rs"), LineKind::FileHeader);
        assert_eq!(line_kind("+++ b/src/main.rs"), LineKind::FileHeader);
        assert_eq!(line_kind("+let x = 1;"), LineKind::Added);
        assert_eq!(line_kind("-let x = 1;"), LineKind::Removed);
        assert_eq!(line_kind(" fn main() {"), LineKind::Context);
        assert_eq!(line_kind("diff --git a/x b/x"), LineKind::Meta);
    }

    #[test]
    fn added_removed_hunk_and_context_use_theme_colors() {
        let rows = render_diff(SAMPLE, 80);
        let text = all_text(&rows);
        assert!(text.contains("@@ -1,3 +1,4 @@"), "hunk lost: {text}");
        assert!(
            text.contains("+    println!(\"new\");"),
            "added lost: {text}"
        );
        assert!(
            text.contains("-    println!(\"old\");"),
            "removed lost: {text}"
        );

        let style_of = |needle: &str| -> Option<Style> {
            rows.iter()
                .flat_map(|r| r.iter())
                .find(|(s, _)| s.contains(needle))
                .map(|(_, st)| *st)
        };
        let fg_of = |needle: &str| -> Option<ratatui::style::Color> {
            style_of(needle).and_then(|st| st.fg)
        };
        assert_eq!(
            fg_of("println!(\"new\")"),
            Some(pal().success),
            "added should be success-colored"
        );
        assert_eq!(
            fg_of("println!(\"old\")"),
            Some(pal().error),
            "removed should be error-colored"
        );
        assert_eq!(
            fg_of("@@ -1,3"),
            Some(pal().secondary),
            "hunk header should be secondary"
        );
        assert_eq!(
            fg_of("fn main()"),
            Some(pal().muted),
            "context should be muted"
        );
        assert_eq!(
            fg_of("--- a/src/main.rs"),
            Some(pal().secondary),
            "file header should be distinct"
        );
        assert!(style_of("--- a/src/main.rs")
            .map(|s| s.add_modifier.contains(Modifier::BOLD))
            .unwrap_or(false));
    }

    #[test]
    fn wraps_long_lines_inside_the_width() {
        let long = format!("+{}\n", "word ".repeat(60));
        let rows = render_diff(&long, 40);
        assert!(rows.len() > 5, "expected wrapping: {rows:?}");
        for row in &rows {
            assert!(row_width(row) <= 40, "row overflow: {row:?}");
        }
        // Hard-break a single long token too.
        let rows = render_diff(&format!("+{}\n", "x".repeat(500)), 20);
        for row in &rows {
            assert!(row_width(row) <= 20, "hard break overflow: {row:?}");
        }
    }

    #[test]
    fn empty_and_width_extremes_never_panic() {
        assert!(render_diff("", 80).is_empty());
        assert!(render_diff("   \n", 80).is_empty());
        for w in [0usize, 1, 2, 3, 4] {
            let rows = render_diff(SAMPLE, w);
            assert!(!rows.is_empty(), "width {w} produced nothing");
        }
        // Wide characters are measured, not counted.
        let rows = render_diff("+日本語のテキストがとても長い\n", 12);
        for row in &rows {
            assert!(row_width(row) <= 12, "wide overflow: {row:?}");
        }
    }

    #[test]
    fn plain_text_renders_as_context_without_error() {
        let rows = render_diff("not a diff at all", 80);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].1.fg, Some(pal().muted));
        assert!(all_text(&rows).contains("not a diff at all"));
    }
}
