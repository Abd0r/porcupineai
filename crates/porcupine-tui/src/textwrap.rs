//! Unicode-width aware text helpers for the cockpit HUD.
//!
//! Every string that reaches the terminal goes through these helpers so we
//! never overflow a line and never split a wide grapheme across the edge.

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Display width of a string in terminal cells.
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// True when the char is zero-width (combining marks, variation selectors...).
fn is_zero_width(c: char) -> bool {
    UnicodeWidthChar::width(c) == Some(0)
}

/// Take at most `max` cells from `s`, appending `…` when truncated.
///
/// Returns `(text, width)`; the width is always `<= max` (and `max == 0`
/// yields an empty string).
pub fn truncate_ellipsis(s: &str, max: usize) -> (String, usize) {
    if max == 0 {
        return (String::new(), 0);
    }
    let flat: String = s.replace(['\n', '\r', '\t'], " ");
    if width(&flat) <= max {
        let w = width(&flat);
        return (flat, w);
    }
    if max == 1 {
        return ("…".to_string(), 1);
    }
    let budget = max - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for c in flat.chars() {
        if is_zero_width(c) {
            if !out.is_empty() {
                out.push(c);
            }
            continue;
        }
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push('…');
    let total = used + 1;
    (out, total.min(max))
}

/// Hard-truncate to `max` cells without an ellipsis. Returns `(text, width)`.
pub fn truncate_hard(s: &str, max: usize) -> (String, usize) {
    if max == 0 || s.is_empty() {
        return (String::new(), 0);
    }
    // Fast path for printable ASCII segments (99% of TUI spans): avoids
    // intermediate `s.replace(...)` allocation and Unicode width lookups.
    if s.bytes().all(|b| (0x20..0x7f).contains(&b)) {
        let take = s.len().min(max);
        return (s[..take].to_string(), take);
    }
    let flat: String = s.replace(['\n', '\r', '\t'], " ");
    let mut out = String::with_capacity(flat.len().min(max * 2));
    let mut used = 0usize;
    for c in flat.chars() {
        if is_zero_width(c) {
            if !out.is_empty() {
                out.push(c);
            }
            continue;
        }
        let w = UnicodeWidthChar::width(c).unwrap_or(0);
        if used + w > max {
            break;
        }
        out.push(c);
        used += w;
    }
    (out, used)
}

/// Wrap a single logical line to `max` cells, honoring embedded newlines.
///
/// Word boundaries are preferred; words longer than the line are hard-broken.
/// The result never contains a line wider than `max` (when `max >= 1`).
pub fn wrap_text(s: &str, max: usize) -> Vec<String> {
    if max == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for logical in s.split('\n') {
        let logical = logical.trim_end_matches('\r').replace('\t', "    ");
        if logical.is_empty() {
            out.push(String::new());
            continue;
        }
        wrap_single_line(&logical, max, &mut out);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn wrap_single_line(line: &str, max: usize, out: &mut Vec<String>) {
    // Split into words keeping the whitespace so indentation survives.
    let mut current = String::new();
    let mut cur_w = 0usize;
    let mut iter = line.split_inclusive(' ').peekable();
    while let Some(chunk) = iter.next() {
        let chunk_w = width(chunk);
        let trimmed = chunk.trim_end_matches(' ');
        let _ = trimmed;
        if cur_w > 0 && cur_w + chunk_w > max + 1 {
            // The chunk (plus a space) does not fit on the current line.
            out.push(std::mem::take(&mut current));
            cur_w = 0;
        }
        if chunk_w <= max {
            current.push_str(chunk);
            cur_w += chunk_w;
            // Trim trailing space that would push past the boundary.
            while cur_w > max && current.ends_with(' ') {
                current.pop();
                cur_w -= 1;
            }
            continue;
        }
        // Word is wider than the line: hard break it.
        if cur_w > 0 {
            out.push(std::mem::take(&mut current));
            cur_w = 0;
        }
        let mut first = true;
        for c in chunk.chars() {
            if c == ' ' {
                // A bare separator: stop and let the next word start.
                if !first {
                    break;
                }
                continue;
            }
            first = false;
            let cw = UnicodeWidthChar::width(c).unwrap_or(0);
            if cur_w + cw > max {
                out.push(std::mem::take(&mut current));
                cur_w = 0;
            }
            current.push(c);
            cur_w += cw;
        }
        while cur_w > max && current.ends_with(' ') {
            current.pop();
            cur_w -= 1;
        }
        let _ = iter.peek();
    }
    out.push(current);
}

/// Pad `s` with spaces on the right to exactly `target` cells (truncating when
/// wider). Returns the padded text and its width.
pub fn padded(s: &str, target: usize) -> (String, usize) {
    let (txt, w) = truncate_hard(s, target);
    if w >= target {
        return (txt, w);
    }
    let mut out = txt;
    out.push_str(&" ".repeat(target - w));
    (out, target)
}

/// Fit a list of `(text, style, weight)` chips into `budget` cells.
/// Priority is given to earlier items; returns the rendered string.
pub fn fit_chips(parts: &[String], budget: usize, sep: &str) -> String {
    let sep_w = width(sep);
    let mut out = String::new();
    let mut used = 0usize;
    for p in parts {
        let pw = width(p);
        let need = if used == 0 { pw } else { pw + sep_w };
        if used + need > budget {
            break;
        }
        if used > 0 {
            out.push_str(sep);
            used += sep_w;
        }
        out.push_str(p);
        used += pw;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_with_ellipsis() {
        assert_eq!(truncate_ellipsis("hello", 10).0, "hello");
        assert_eq!(truncate_ellipsis("hello world", 8).0, "hello w…");
        assert_eq!(truncate_ellipsis("hello", 1).0, "…");
        assert_eq!(truncate_ellipsis("hello", 0).0, "");
    }

    #[test]
    fn wraps_inside_width() {
        for line in wrap_text("the quick brown fox jumps over the lazy dog", 12) {
            assert!(width(&line) <= 12, "line too wide: {line:?}");
        }
        let lines = wrap_text("a\n\nb", 5);
        assert_eq!(lines, vec!["a", "", "b"]);
    }

    #[test]
    fn hard_breaks_overlong_words() {
        let lines = wrap_text("supercalifragilistic", 6);
        for line in &lines {
            assert!(width(line) <= 6, "line too wide: {line:?}");
        }
        assert_eq!(lines.concat(), "supercalifragilistic");
    }

    #[test]
    fn zero_width_is_stable() {
        let (t, w) = truncate_hard("abcde", 3);
        assert_eq!((t.as_str(), w), ("abc", 3));
        assert!(width("◇ キャ") > 0);
    }
}
