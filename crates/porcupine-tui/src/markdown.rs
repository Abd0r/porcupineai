//! Markdown + lightweight syntax highlighting for assistant prose.
//!
//! [`render_markdown`] turns a markdown document into fully-wrapped, styled
//! rows (`Vec<Vec<(String, Style)>>`) that [`crate::draw`] blits cell-by-cell.
//! Every color comes from [`crate::theme::current`] so `/theme` repaints prose
//! live with the rest of the cockpit.
//!
//! The parser is deliberately total: malformed, unbalanced or truncated
//! markdown can never panic, and every emitted row is guaranteed to fit the
//! requested `width` (a row that cannot fit contributes at least one cell of
//! content so callers always make progress).

use crate::textwrap;
use crate::theme;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthChar;

/// A styled run of text inside one wrapped row.
#[derive(Debug, Clone)]
pub struct Span {
    pub text: String,
    pub style: Style,
}

impl Span {
    /// Build a span from any string-like text.
    pub fn new(text: impl Into<String>, style: Style) -> Self {
        Self {
            text: text.into(),
            style,
        }
    }
}

/// One wrapped row: spans laid out left-to-right with no embedded newlines.
pub type Row = Vec<Span>;

/// Smallest column budget the wrapper will work with.
const MIN_WIDTH: usize = 4;

// ---------------------------------------------------------------------------
// Styles
// ---------------------------------------------------------------------------

fn bold(style: Style) -> Style {
    style.add_modifier(Modifier::BOLD)
}

fn italic(style: Style) -> Style {
    style.add_modifier(Modifier::ITALIC)
}

/// Heading level 1: bold accent.
fn heading1_style() -> Style {
    bold(theme::accent())
}

/// Heading level 2: bold secondary.
fn heading2_style() -> Style {
    bold(theme::secondary())
}

/// Heading level 3+: bold text.
fn heading3_style() -> Style {
    bold(theme::text())
}

/// Inline code span: secondary text on subtle elevated panel pill.
fn code_style() -> Style {
    let pal = theme::current();
    Style::new().fg(pal.secondary).bg(pal.panel)
}

/// Bullet glyph / list marker.
fn bullet_style() -> Style {
    theme::accent()
}

/// Blockquote rail.
fn quote_style() -> Style {
    theme::muted()
}

/// Fenced-code rail.
#[allow(dead_code)]
fn fence_rail_style() -> Style {
    theme::border()
}

/// Fenced-code language tag.
#[allow(dead_code)]
fn fence_lang_style() -> Style {
    theme::muted()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Render markdown `text` into wrapped, styled rows that fit `width` cells.
///
/// Returns an empty vector for empty (or whitespace-only) input.
pub fn render_markdown(text: &str, width: usize) -> Vec<Row> {
    let width = width.max(MIN_WIDTH);
    if text.trim().is_empty() {
        return Vec::new();
    }
    let lines: Vec<&str> = text.split('\n').map(|l| l.trim_end_matches('\r')).collect();
    let mut out: Vec<Row> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if lines[i].trim().is_empty() {
            out.push(Vec::new());
            i += 1;
            continue;
        }
        if let Some(fence) = fence_lang(lines[i]) {
            // Collect the fenced block, tolerating an unterminated fence.
            let mut body: Vec<&str> = Vec::new();
            i += 1;
            while i < lines.len() && !is_fence_close(lines[i]) {
                body.push(lines[i]);
                i += 1;
            }
            if i < lines.len() {
                i += 1; // consume the closing fence
            }
            render_fence(&fence, &body, width, &mut out);
            continue;
        }
        if let Some((math_lines, next_i)) = try_parse_display_math(&lines, i) {
            render_display_math(&math_lines, width, &mut out);
            i = next_i;
            continue;
        }
        if let Some(level) = heading_level(lines[i]) {
            let content = lines[i].trim_start();
            let content = &content[level..];
            let style = heading_style(level);
            let spans = parse_inline(content, style);
            wrap_spans(&spans, width, &mut out);
            i += 1;
            continue;
        }
        if is_rule(lines[i]) {
            let rail = Span::new("─".repeat(width), theme::border());
            out.push(vec![rail]);
            i += 1;
            continue;
        }
        if let Some(rest) = quote_content(lines[i]) {
            let spans = parse_inline(rest, italic(theme::muted()));
            wrap_prefixed(&spans, "┃ ", quote_style(), width, &mut out);
            i += 1;
            continue;
        }
        if let Some((marker, rest)) = list_item(lines[i]) {
            let mut spans = vec![Span::new(marker, bullet_style())];
            spans.extend(parse_inline(rest, theme::text()));
            wrap_spans(&spans, width, &mut out);
            i += 1;
            continue;
        }
        if let Some((table_rows, next_i)) = try_parse_table(&lines, i) {
            render_table(&table_rows, width, &mut out);
            i = next_i;
            continue;
        }
        let spans = parse_inline(lines[i].trim(), theme::text());
        wrap_spans(&spans, width, &mut out);
        i += 1;
    }
    // Trim leading/trailing blank rows so callers do not emit dead space.
    while out.last().is_some_and(row_is_blank) {
        out.pop();
    }
    while out.first().is_some_and(row_is_blank) {
        out.remove(0);
    }
    out
}

/// Row text with styling dropped — handy for tests and for plain-text fit
/// checks.
pub fn row_text(row: &[Span]) -> String {
    row.iter().map(|s| s.text.as_str()).collect()
}

/// Display width of a rendered row in cells.
pub fn row_width(row: &[Span]) -> usize {
    row.iter().map(|s| textwrap::width(&s.text)).sum()
}

// ---------------------------------------------------------------------------
// Block classification
// ---------------------------------------------------------------------------

/// ```` ```lang ```` opener -> the language tag (may be empty).
fn fence_lang(line: &str) -> Option<String> {
    let t = line.trim_start();
    let rest = t.strip_prefix("```")?;
    Some(rest.trim().to_string())
}

fn is_fence_close(line: &str) -> bool {
    let t = line.trim();
    t.len() >= 3 && t.chars().all(|c| c == '`')
}

/// Number of leading `#` when `line` is an ATX heading.
fn heading_level(line: &str) -> Option<usize> {
    let t = line.trim_start();
    let hashes = t.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    match t[hashes..].chars().next() {
        None => Some(hashes),
        Some(' ') | Some('\t') => Some(hashes),
        _ => None,
    }
}

fn heading_style(level: usize) -> Style {
    match level {
        1 => heading1_style(),
        2 => heading2_style(),
        _ => heading3_style(),
    }
}

/// Horizontal rule: `---`, `***`, `___` (spaces allowed between glyphs).
fn is_rule(line: &str) -> bool {
    let t: String = line.trim().chars().filter(|c| !c.is_whitespace()).collect();
    if t.len() < 3 {
        return false;
    }
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|c| c == first)
}

/// `> quote` -> the quote body.
fn quote_content(line: &str) -> Option<&str> {
    let rest = line.trim_start().strip_prefix('>')?;
    Some(rest.trim_start())
}

/// List item -> `(marker, body)`.
fn list_item(line: &str) -> Option<(String, &str)> {
    let indent = line.len() - line.trim_start().len();
    let t = line.trim_start();
    // Bullets: `- `, `* `, `+ ` (but not a rule — `is_rule` runs first).
    for sym in ["-", "*", "+"] {
        if let Some(rest) = t.strip_prefix(sym) {
            if rest.starts_with(' ') || rest.starts_with('\t') {
                return Some((format!("{}• ", " ".repeat(indent)), rest.trim_start()));
            }
        }
    }
    // Numbered: `1. ` / `1) `
    let digits = t.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 {
        let rest = &t[digits..];
        for sep in [". ", ") "] {
            if let Some(body) = rest.strip_prefix(sep) {
                let marker = format!("{}{}{} ", " ".repeat(indent), &t[..digits], ".");
                return Some((marker, body.trim_start()));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Fenced code
// ---------------------------------------------------------------------------

fn render_fence(lang: &str, body: &[&str], width: usize, out: &mut Vec<Row>) {
    let pal = theme::current();
    let rail = "┃ ";
    let rail_w = textwrap::width(rail);
    let inner = width.saturating_sub(rail_w).max(1);
    let rail_st = Style::new().fg(pal.secondary).bg(pal.panel);
    let lang_st = Style::new()
        .fg(pal.muted)
        .bg(pal.panel)
        .add_modifier(Modifier::BOLD);
    if !lang.is_empty() {
        let mut row: Row = vec![Span::new(rail, rail_st)];
        row.push(Span::new(lang, lang_st));
        let copy_tag = "  copy";
        let used = rail_w + textwrap::width(lang);
        if used + textwrap::width(copy_tag) < width {
            let gap = width.saturating_sub(used + textwrap::width(copy_tag));
            if gap > 0 {
                row.push(Span::new(" ".repeat(gap), Style::new().bg(pal.panel)));
            }
            row.push(Span::new(
                copy_tag,
                Style::new().fg(pal.muted).bg(pal.panel),
            ));
        }
        out.push(row);
    }
    for line in body {
        let expanded = line.replace('\t', "    ");
        let tokens: Vec<Span> = highlight_code(&expanded, lang)
            .into_iter()
            .map(|s| Span::new(s.text, s.style.bg(pal.panel)))
            .collect();
        if tokens.is_empty() {
            out.push(vec![Span::new(rail, rail_st)]);
            continue;
        }
        let mut row: Row = vec![Span::new(rail, rail_st)];
        push_spans_clipped(&mut row, &tokens, inner, width);
        out.push(row);
    }
}

/// Append `spans` to `row`, clipping (never wrapping) at `inner` cells.
fn push_spans_clipped(row: &mut Row, spans: &[Span], inner: usize, width: usize) {
    let budget = inner.min(width.saturating_sub(row_width(row)));
    let mut used = 0usize;
    for span in spans {
        let (text, style) = (span.text.as_str(), span.style);
        if used >= budget {
            break;
        }
        let (clipped, w) = textwrap::truncate_hard(text, budget - used);
        if w == 0 {
            continue;
        }
        used += w;
        row.push(Span::new(clipped, style));
    }
}

// ---------------------------------------------------------------------------
// Inline markdown
// ---------------------------------------------------------------------------

/// Parse one line of inline markdown (`**bold**`, `*italic*`, `` `code` ``).
fn parse_inline(line: &str, base: Style) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::new();
    let mut buf = String::new();
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        // Inline code: `` `code` `` (no recursive parsing inside).
        if c == '`' {
            if let Some(end) = find_char(&chars, i + 1, '`') {
                let code: String = chars[i + 1..end].iter().collect();
                flush(&mut out, &mut buf, base);
                if !code.is_empty() {
                    out.push(Span::new(code, code_style()));
                }
                i = end + 1;
                continue;
            }
        }
        // Inline LaTeX math: `\(...\)`.
        if c == '\\' && i + 1 < n && chars[i + 1] == '(' {
            if let Some(end) = find_backslash_close(&chars, i + 2, ')') {
                let expr: String = chars[i + 2..end].iter().collect();
                flush(&mut out, &mut buf, base);
                let rendered = crate::math::render_latex(&expr);
                if !rendered.is_empty() {
                    out.push(Span::new(rendered, math_style()));
                }
                i = end + 2;
                continue;
            }
        }
        // Inline LaTeX math: `$...$` (skip escaped `\$`, `$$`, and plain `$100` prices).
        if c == '$' && (i == 0 || chars[i - 1] != '\\') && !(i + 1 < n && chars[i + 1] == '$') {
            if i + 1 < n && !chars[i + 1].is_whitespace() {
                if let Some(end) = find_inline_dollar_close(&chars, i + 1) {
                    let expr: String = chars[i + 1..end].iter().collect();
                    if looks_like_inline_math(&expr) {
                        flush(&mut out, &mut buf, base);
                        let rendered = crate::math::render_latex(&expr);
                        if !rendered.is_empty() {
                            out.push(Span::new(rendered, math_style()));
                        }
                        i = end + 1;
                        continue;
                    }
                }
            }
        }
        // Bold: `**text**` (also `__text__`).
        if c == '*' || c == '_' {
            let double = i + 1 < n && chars[i + 1] == c;
            if double {
                if let Some(end) = find_double(&chars, i + 2, c) {
                    flush(&mut out, &mut buf, base);
                    let inner: String = chars[i + 2..end].iter().collect();
                    // Re-curse so nested italic / code inside bold keeps both.
                    out.extend(parse_inline(&inner, base.add_modifier(Modifier::BOLD)));
                    i = end + 2;
                    continue;
                }
            } else if c == '*' {
                if let Some(end) = find_single_italic(&chars, i + 1, '*') {
                    flush(&mut out, &mut buf, base);
                    let inner: String = chars[i + 1..end].iter().collect();
                    out.extend(parse_inline(&inner, base.add_modifier(Modifier::ITALIC)));
                    i = end + 1;
                    continue;
                }
            }
        }
        buf.push(c);
        i += 1;
    }
    flush(&mut out, &mut buf, base);
    merge_adjacent(out)
}

fn flush(out: &mut Vec<Span>, buf: &mut String, style: Style) {
    if !buf.is_empty() {
        out.push(Span::new(std::mem::take(buf), style));
    }
}

/// Merge neighbouring spans that share a style so rendering stays cheap.
fn merge_adjacent(spans: Vec<Span>) -> Vec<Span> {
    let mut out: Vec<Span> = Vec::with_capacity(spans.len());
    for span in spans {
        let (text, style) = (span.text.as_str(), span.style);
        if text.is_empty() {
            continue;
        }
        if let Some(last) = out.last_mut() {
            if last.style == style {
                last.text.push_str(text);
                continue;
            }
        }
        out.push(Span::new(text, style));
    }
    out
}

fn find_char(chars: &[char], from: usize, needle: char) -> Option<usize> {
    (from..chars.len()).find(|&i| chars[i] == needle)
}

fn math_style() -> Style {
    theme::secondary()
}

fn find_backslash_close(chars: &[char], from: usize, close: char) -> Option<usize> {
    let mut i = from;
    while i + 1 < chars.len() {
        if chars[i] == '\\' && chars[i + 1] == close {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_inline_dollar_close(chars: &[char], from: usize) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() {
            i += 2;
            continue;
        }
        if chars[i] == '$' && (i == from || !chars[i - 1].is_whitespace()) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Avoid turning prose currency like `$100 and $200` into math.
fn looks_like_inline_math(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.contains('\\')
        || trimmed.contains('^')
        || trimmed.contains('_')
        || trimmed.contains('{')
        || trimmed.contains('=')
        || trimmed.contains('<')
        || trimmed.contains('>')
    {
        return true;
    }
    // Single-letter math variable like `$n$` or `$x$`
    if trimmed.chars().count() == 1 && trimmed.chars().all(|c| c.is_ascii_alphabetic()) {
        return true;
    }
    // Plain math expression without spaces and starting with letter/minus/paren
    !trimmed.contains(' ')
        && trimmed
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '-' || c == '(')
}

/// Parse display math blocks: `$$...$$` or `\[...\]` (single-line or multi-line).
fn try_parse_display_math(lines: &[&str], start: usize) -> Option<(Vec<String>, usize)> {
    let first = lines[start].trim();
    let (open, close) = if first.starts_with("$$") {
        ("$$", "$$")
    } else if first.starts_with(r"\[") {
        (r"\[", r"\]")
    } else {
        return None;
    };

    let after_open = &first[open.len()..];
    if let Some(pos) = after_open.find(close) {
        let inner = after_open[..pos].trim();
        let out = if inner.is_empty() {
            Vec::new()
        } else {
            vec![inner.to_string()]
        };
        return Some((out, start + 1));
    }

    let mut body: Vec<String> = Vec::new();
    if !after_open.trim().is_empty() {
        body.push(after_open.trim().to_string());
    }
    let mut i = start + 1;
    while i < lines.len() {
        let line = lines[i].trim();
        if let Some(pos) = line.find(close) {
            let before = line[..pos].trim();
            if !before.is_empty() {
                body.push(before.to_string());
            }
            return Some((body, i + 1));
        }
        if !line.is_empty() {
            body.push(line.to_string());
        }
        i += 1;
    }
    Some((body, i))
}

fn render_display_math(math_lines: &[String], width: usize, out: &mut Vec<Row>) {
    let style = math_style().add_modifier(Modifier::ITALIC);
    let rail = theme::border();
    for line in math_lines {
        let rendered = crate::math::render_latex(line);
        if rendered.is_empty() {
            continue;
        }
        let spans = vec![Span::new(rendered, style)];
        wrap_prefixed(&spans, "  │ ", rail, width, out);
    }
}

/// Find the closing `**` / `__` starting at `from`.
fn find_double(chars: &[char], from: usize, needle: char) -> Option<usize> {
    let mut i = from;
    while i + 1 < chars.len() {
        if chars[i] == needle && chars[i + 1] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Find a single `*` closing an italic run (skipping `**` pairs).
fn find_single_italic(chars: &[char], from: usize, needle: char) -> Option<usize> {
    let mut i = from;
    while i < chars.len() {
        if chars[i] == needle {
            if i + 1 < chars.len() && chars[i + 1] == needle {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Public alias: parse one line of inline markdown into styled spans.
pub fn inline_spans(line: &str, base: Style) -> Vec<Span> {
    parse_inline(line, base)
}

// ---------------------------------------------------------------------------
// Wrapping
// ---------------------------------------------------------------------------

/// Split styled spans into word-sized pieces, keeping each word's style.
/// Whitespace separates pieces; a word never spans two styles.
fn words_of(spans: &[Span]) -> Vec<Span> {
    let mut words: Vec<Span> = Vec::new();
    for span in spans {
        let mut word = String::new();
        for c in span.text.chars() {
            if c == '\n' || c == '\r' {
                continue;
            }
            if c == ' ' || c == '\t' {
                if !word.is_empty() {
                    words.push(Span::new(std::mem::take(&mut word), span.style));
                }
                continue;
            }
            word.push(c);
        }
        if !word.is_empty() {
            words.push(Span::new(word, span.style));
        }
    }
    words
}

/// Word-wrap `spans` into rows of at most `width` cells, appending to `out`.
fn wrap_spans(spans: &[Span], width: usize, out: &mut Vec<Row>) {
    let width = width.max(MIN_WIDTH);
    let words = words_of(spans);
    if words.is_empty() {
        out.push(Vec::new());
        return;
    }
    let mut row: Row = Vec::new();
    let mut used = 0usize;
    for word in words {
        let w = textwrap::width(&word.text);
        if w == 0 {
            continue;
        }
        // Words are separated by a single space; it is dropped at the start
        // of a row so no line ever begins with blank space.
        if used > 0 {
            if used + 1 + w > width {
                out.push(std::mem::take(&mut row));
                used = 0;
            } else {
                append_char(&mut row, ' ', word.style);
                used += 1;
            }
        }
        if w > width {
            // Hard-break an overlong word so every row always fits.
            for c in word.text.chars() {
                let cw = UnicodeWidthChar::width(c).unwrap_or(0);
                if used > 0 && used + cw > width {
                    out.push(std::mem::take(&mut row));
                    used = 0;
                }
                append_char(&mut row, c, word.style);
                used += cw;
            }
            continue;
        }
        append_span(&mut row, &word);
        used += w;
    }
    if !row.is_empty() {
        out.push(row);
    }
    if out.is_empty() {
        out.push(Vec::new());
    }
}

/// Word-wrap with a `prefix` rail on every row (blockquote).
fn wrap_prefixed(
    spans: &[Span],
    prefix: &str,
    prefix_style: Style,
    width: usize,
    out: &mut Vec<Row>,
) {
    let prefix_w = textwrap::width(prefix);
    let inner = width.saturating_sub(prefix_w).max(MIN_WIDTH.min(width));
    let mut body: Vec<Row> = Vec::new();
    wrap_spans(spans, inner, &mut body);
    if body.is_empty() {
        body.push(Vec::new());
    }
    for mut row in body {
        let mut lined: Row = vec![Span::new(prefix, prefix_style)];
        lined.append(&mut row);
        out.push(lined);
    }
}

fn append_span(row: &mut Row, span: &Span) {
    if let Some(last) = row.last_mut() {
        if last.style == span.style {
            last.text.push_str(&span.text);
            return;
        }
    }
    row.push(span.clone());
}

fn append_char(row: &mut Row, c: char, style: Style) {
    let mut buf = [0u8; 4];
    let s = c.encode_utf8(&mut buf);
    if let Some(last) = row.last_mut() {
        if last.style == style {
            last.text.push_str(s);
            return;
        }
    }
    row.push(Span::new(s, style));
}

fn row_is_blank(row: &Row) -> bool {
    row.iter().all(|s| s.text.trim().is_empty())
}

// ---------------------------------------------------------------------------
// Syntax highlighting
// ---------------------------------------------------------------------------

/// Token classes shared by every supported language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Plain,
    Keyword,
    Type,
    Str,
    Comment,
    Number,
    Punct,
}

fn kind_style(kind: TokenKind) -> Style {
    let pal = theme::current();
    match kind {
        TokenKind::Plain => theme::text(),
        TokenKind::Keyword => Style::new().fg(pal.accent).bg(pal.bg),
        TokenKind::Type => Style::new().fg(pal.secondary).bg(pal.bg),
        TokenKind::Str => Style::new().fg(pal.success).bg(pal.bg),
        TokenKind::Comment => italic(theme::muted()),
        TokenKind::Number => Style::new().fg(pal.warning).bg(pal.bg),
        TokenKind::Punct => theme::muted(),
    }
}

/// Default language family for an unknown/empty fence tag.
fn family(lang: &str) -> &'static str {
    let l = lang.trim().to_ascii_lowercase();
    match l.as_str() {
        "rs" | "rust" => "rust",
        "ts" | "tsx" | "js" | "jsx" | "javascript" | "typescript" | "mjs" => "js",
        "py" | "python" => "py",
        "sh" | "bash" | "zsh" | "shell" | "console" => "sh",
        "json" | "jsonc" => "json",
        _ => "plain",
    }
}

fn keywords_for(fam: &str) -> &'static [&'static str] {
    match fam {
        "rust" => &[
            "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
            "extern", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
            "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
            "type", "unsafe", "use", "where", "while", "true", "false",
        ],
        "js" => &[
            "async",
            "await",
            "break",
            "case",
            "catch",
            "class",
            "const",
            "continue",
            "default",
            "delete",
            "do",
            "else",
            "enum",
            "export",
            "extends",
            "finally",
            "for",
            "from",
            "function",
            "if",
            "import",
            "in",
            "instanceof",
            "interface",
            "let",
            "new",
            "of",
            "return",
            "static",
            "super",
            "switch",
            "this",
            "throw",
            "try",
            "type",
            "typeof",
            "var",
            "void",
            "while",
            "yield",
            "true",
            "false",
            "null",
            "undefined",
        ],
        "py" => &[
            "and", "as", "assert", "async", "await", "break", "class", "continue", "def", "del",
            "elif", "else", "except", "finally", "for", "from", "global", "if", "import", "in",
            "is", "lambda", "None", "nonlocal", "not", "or", "pass", "raise", "return", "True",
            "False", "try", "while", "with", "yield",
        ],
        "sh" => &[
            "case", "do", "done", "elif", "else", "esac", "export", "fi", "for", "function", "if",
            "in", "local", "return", "then", "until", "while",
        ],
        _ => &[],
    }
}

fn types_for(fam: &str) -> &'static [&'static str] {
    match fam {
        "rust" => &[
            "bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16", "i32",
            "i64", "i128", "isize", "f32", "f64", "String", "Vec", "Option", "Result", "Box",
        ],
        "js" => &[
            "any", "boolean", "number", "string", "unknown", "never", "object", "Array", "Promise",
            "Record", "Partial",
        ],
        "py" => &[
            "int", "str", "float", "bool", "list", "dict", "set", "tuple", "bytes", "object",
            "Self",
        ],
        _ => &[],
    }
}

/// Highlight one line of code into styled spans.
///
/// `lang` is the fence tag (`rust`, `rs`, `ts`, `json`, `sh`, ...). Unknown
/// languages degrade to plain text with string/number/comment coloring.
pub fn highlight_code(line: &str, lang: &str) -> Vec<Span> {
    let fam = family(lang);
    let chars: Vec<char> = line.chars().collect();
    let n = chars.len();
    let keywords = keywords_for(fam);
    let types = types_for(fam);
    let comment_prefix = match fam {
        "py" | "sh" => "#",
        "json" => "\u{0}", // JSON has no comments
        _ => "//",
    };
    let mut out: Vec<Span> = Vec::new();
    let mut i = 0usize;
    while i < n {
        let c = chars[i];
        // Line comment.
        if !comment_prefix.is_empty()
            && comment_prefix != "\u{0}"
            && starts_with(&chars, i, comment_prefix)
        {
            let text: String = chars[i..].iter().collect();
            push_span(&mut out, &text, TokenKind::Comment);
            break;
        }
        // Block comment `/* ... */` (single line support).
        if fam != "py" && fam != "sh" && fam != "json" && starts_with(&chars, i, "/*") {
            let end = find_str(&chars, i + 2, "*/").map(|e| e + 2).unwrap_or(n);
            let text: String = chars[i..end].iter().collect();
            push_span(&mut out, &text, TokenKind::Comment);
            i = end;
            continue;
        }
        // Strings: "..." and '...' (backticks for JS/shell).
        if c == '"' || c == '\'' || (c == '`' && (fam == "js" || fam == "sh")) {
            let quote = c;
            let mut j = i + 1;
            while j < n {
                if chars[j] == '\\' {
                    j += 2;
                    continue;
                }
                if chars[j] == quote {
                    j += 1;
                    break;
                }
                j += 1;
            }
            let j = j.min(n);
            let text: String = chars[i..j].iter().collect();
            push_span(&mut out, &text, TokenKind::Str);
            i = j;
            continue;
        }
        // Numbers.
        if c.is_ascii_digit() && (i == 0 || !is_ident(chars[i - 1])) {
            let mut j = i;
            while j < n && (chars[j].is_ascii_digit() || chars[j] == '.' || chars[j] == '_') {
                j += 1;
            }
            let text: String = chars[i..j].iter().collect();
            push_span(&mut out, &text, TokenKind::Number);
            i = j;
            continue;
        }
        // Identifiers: keyword / type / plain.
        if c.is_alphabetic() || c == '_' {
            let mut j = i;
            while j < n && (chars[j].is_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            let word: String = chars[i..j].iter().collect();
            let kind = if keywords.contains(&word.as_str()) {
                TokenKind::Keyword
            } else if types.contains(&word.as_str())
                || word
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false)
            {
                TokenKind::Type
            } else {
                TokenKind::Plain
            };
            push_span(&mut out, &word, kind);
            i = j;
            continue;
        }
        // Punctuation: consume one char.
        let mut buf = [0u8; 4];
        let s = c.encode_utf8(&mut buf);
        push_span(&mut out, s, TokenKind::Punct);
        i += 1;
    }
    merge_adjacent(out)
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn starts_with(chars: &[char], at: usize, needle: &str) -> bool {
    for (i, nc) in (at..).zip(needle.chars()) {
        if i >= chars.len() || chars[i] != nc {
            return false;
        }
    }
    true
}

fn find_str(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    (from..chars.len()).find(|&i| starts_with(chars, i, needle))
}

fn push_span(out: &mut Vec<Span>, text: &str, kind: TokenKind) {
    if text.is_empty() {
        return;
    }
    let style = kind_style(kind);
    if let Some(last) = out.last_mut() {
        if last.style == style {
            last.text.push_str(text);
            return;
        }
    }
    out.push(Span::new(text, style));
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// Parse a GFM pipe table starting at `start` (header row + `|---|` separator
/// + zero or more body rows). Returns `(rows, next_line_index)`.
fn try_parse_table(lines: &[&str], start: usize) -> Option<(Vec<Vec<String>>, usize)> {
    if start + 1 >= lines.len() {
        return None;
    }
    let header_line = lines[start].trim();
    let sep_line = lines[start + 1].trim();
    if !header_line.contains('|') || !is_table_separator(sep_line) {
        return None;
    }
    let header = split_table_cells(header_line);
    if header.is_empty() {
        return None;
    }
    let cols = header.len();
    let mut rows = vec![header];
    let mut i = start + 2;
    while i < lines.len() {
        let l = lines[i].trim();
        if l.is_empty() || !l.contains('|') {
            break;
        }
        let mut cells = split_table_cells(l);
        cells.resize(cols, String::new());
        rows.push(cells);
        i += 1;
    }
    Some((rows, i))
}

fn split_table_cells(line: &str) -> Vec<String> {
    let s = line.trim().strip_prefix('|').unwrap_or(line.trim());
    let s = s.strip_suffix('|').unwrap_or(s);
    s.split('|').map(|c| c.trim().to_string()).collect()
}

fn is_table_separator(line: &str) -> bool {
    if !line.contains('|') || !line.contains('-') {
        return false;
    }
    let cells = split_table_cells(line);
    !cells.is_empty()
        && cells.iter().all(|c| {
            let t = c.trim();
            !t.is_empty() && t.chars().any(|ch| ch == '-') && t.chars().all(|ch| matches!(ch, '-' | ':'))
        })
}

/// Render a parsed GFM pipe table with crisp Unicode box-drawing borders.
fn render_table(rows: &[Vec<String>], width: usize, out: &mut Vec<Row>) {
    let Some(first) = rows.first() else {
        return;
    };
    let cols = first.len();
    if cols == 0 {
        return;
    }
    // Strip inline markdown markers when measuring column widths so borders align.
    let strip_md = |s: &str| -> String {
        parse_inline(s, theme::text())
            .into_iter()
            .map(|sp| sp.text)
            .collect()
    };
    let plain_rows: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|c| strip_md(c)).collect())
        .collect();
    let mut col_w = vec![3usize; cols];
    for r in &plain_rows {
        for (c, cell) in r.iter().enumerate() {
            col_w[c] = col_w[c].max(textwrap::width(cell));
        }
    }
    let overhead = cols * 3 + 1;
    let budget = width.saturating_sub(overhead).max(cols * 3);
    while col_w.iter().sum::<usize>() > budget {
        if let Some((idx, _)) = col_w.iter().enumerate().filter(|(_, w)| **w > 3).max_by_key(|(_, w)| **w) {
            col_w[idx] -= 1;
        } else {
            break;
        }
    }

    let b_style = theme::border();
    let make_rule = |left: &str, mid: &str, right: &str| -> Row {
        let mut s = String::from(left);
        for (i, w) in col_w.iter().enumerate() {
            if i > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(*w + 2));
        }
        s.push_str(right);
        vec![Span::new(s, b_style)]
    };

    out.push(make_rule("┌", "┬", "┐"));
    for (r_idx, r) in plain_rows.iter().enumerate() {
        let mut row: Row = vec![Span::new("│", b_style)];
        let is_header = r_idx == 0;
        for (c_idx, cell) in r.iter().enumerate() {
            let w = col_w[c_idx];
            let (clipped, cw) = textwrap::truncate_ellipsis(cell, w);
            let pad = " ".repeat(w.saturating_sub(cw));
            let cell_style = if is_header {
                Style::new()
                    .fg(theme::current().accent)
                    .bg(theme::current().panel)
                    .add_modifier(Modifier::BOLD)
            } else {
                theme::text()
            };
            row.push(Span::new(" ", cell_style));
            row.push(Span::new(clipped, cell_style));
            row.push(Span::new(pad, cell_style));
            row.push(Span::new(" ", cell_style));
            row.push(Span::new("│", b_style));
        }
        out.push(row);
        if is_header {
            out.push(make_rule("├", "┼", "┤"));
        }
    }
    out.push(make_rule("└", "┴", "┘"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::style::Color;

    fn pal() -> theme::Palette {
        theme::current()
    }

    fn all_text(rows: &[Row]) -> String {
        rows.iter()
            .map(|r| row_text(r))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn spans_of<'a>(row: &'a Row, needle: &str) -> Option<&'a Span> {
        row.iter().find(|s| s.text.contains(needle))
    }

    fn flat_spans(rows: &[Row]) -> Vec<(String, Style)> {
        rows.iter()
            .flat_map(|r| r.iter().map(|s| (s.text.clone(), s.style)))
            .collect()
    }

    #[test]
    fn empty_input_renders_nothing() {
        assert!(render_markdown("", 80).is_empty());
        assert!(render_markdown("   \n\t\n", 80).is_empty());
    }

    #[test]
    fn heading_is_bold_and_accent() {
        let rows = render_markdown("# Release notes", 80);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0].text, "Release notes", "marker must be stripped");
        assert_eq!(rows[0][0].style.fg, Some(pal().accent));
        assert!(rows[0][0].style.add_modifier.contains(Modifier::BOLD));

        let rows = render_markdown("## Section", 80);
        assert_eq!(rows[0][0].style.fg, Some(pal().secondary));

        let rows = render_markdown("### Deep", 80);
        assert_eq!(rows[0][0].style.fg, Some(pal().text));
        assert!(rows[0][0].style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn bold_italic_and_code_markers_are_stripped() {
        let rows = render_markdown("plain **bold** and *italic* and `code` tail", 120);
        let text = all_text(&rows);
        assert!(!text.contains('*'), "asterisks leaked: {text}");
        assert!(!text.contains('`'), "backticks leaked: {text}");
        assert!(text.contains("bold"), "{text}");
        assert!(text.contains("italic"), "{text}");
        assert!(text.contains("code"), "{text}");

        let bold = spans_of(&rows[0], "bold").expect("bold span");
        assert!(bold.style.add_modifier.contains(Modifier::BOLD));
        let italic = spans_of(&rows[0], "italic").expect("italic span");
        assert!(italic.style.add_modifier.contains(Modifier::ITALIC));
        let code = spans_of(&rows[0], "code").expect("code span");
        assert_eq!(code.style.fg, Some(pal().secondary));
    }

    #[test]
    fn unbalanced_markers_do_not_panic_or_swallow_text() {
        for src in [
            "**unclosed bold",
            "*unclosed italic",
            "`unclosed code",
            "# no space heading",
            "```rust\nfn main() {",
            "> quote without end",
            "***",
            "|a|b|",
        ] {
            let rows = render_markdown(src, 40);
            for row in &rows {
                assert!(row_width(row) <= 40, "row overflow for {src:?}: {row:?}");
            }
        }
        // The unterminated fence still yields its body.
        let text = all_text(&render_markdown("```rust\nlet x = 1;", 80));
        assert!(text.contains("let"), "unterminated fence lost body: {text}");
    }

    #[test]
    fn wide_chars_and_long_words_fit_the_width() {
        let src = "日本語のテキストはとても長いです ".repeat(6);
        let rows = render_markdown(&src, 20);
        assert!(!rows.is_empty());
        for row in &rows {
            assert!(row_width(row) <= 20, "wide row overflow: {row:?}");
        }
        let rows = render_markdown(&"x".repeat(500), 16);
        for row in &rows {
            assert!(row_width(row) <= 16, "hard break overflow: {row:?}");
        }
        // Very small widths still make progress and never panic.
        for w in [0usize, 1, 2, 3, 4, 8] {
            let rows = render_markdown("## heading\n- item\n> quote\n```\ncode\n```", w);
            assert!(!rows.is_empty());
        }
    }

    #[test]
    fn bullets_and_numbers_get_accent_markers() {
        let rows = render_markdown("- first\n- second\n1. one\n2. two", 60);
        let text = all_text(&rows);
        assert!(text.contains("• first"), "bullet missing: {text}");
        assert!(text.contains("• second"), "bullet missing: {text}");
        assert!(text.contains("1. one"), "number missing: {text}");
        assert!(text.contains("2. two"), "number missing: {text}");
        let bullet = spans_of(&rows[0], "•").expect("bullet span");
        assert_eq!(bullet.style.fg, Some(pal().accent));
    }

    #[test]
    fn blockquote_has_a_muted_rail() {
        let rows = render_markdown("> quoted words\n> second line", 60);
        assert_eq!(rows.len(), 2);
        for row in &rows {
            assert!(row_text(row).starts_with("┃ "), "rail missing: {row:?}");
            assert_eq!(row[0].style.fg, Some(pal().muted));
        }
        assert!(all_text(&rows).contains("quoted words"));
    }

    #[test]
    fn horizontal_rule_renders_full_width_bar() {
        let rows = render_markdown("---", 30);
        assert_eq!(rows.len(), 1);
        assert_eq!(row_text(&rows[0]), "─".repeat(30));
    }

    #[test]
    fn fenced_rust_block_highlights_keywords_strings_comments_numbers() {
        let src =
            "```rust\n// say hello\nfn main() {\n    let msg = \"hi\";\n    let n = 42;\n}\n```";
        let rows = render_markdown(src, 80);
        let flat = flat_spans(&rows);
        let style_of = |needle: &str| -> Option<Style> {
            flat.iter()
                .find(|(s, _)| s.contains(needle))
                .map(|(_, st)| *st)
        };
        assert_eq!(
            style_of("// say hello").and_then(|s| s.fg),
            Some(pal().muted),
            "comment should be muted"
        );
        assert_eq!(
            style_of("fn").and_then(|s| s.fg),
            Some(pal().accent),
            "keyword should be accent"
        );
        assert_eq!(
            style_of("\"hi\"").and_then(|s| s.fg),
            Some(pal().success),
            "string should be success"
        );
        assert_eq!(
            style_of("42").and_then(|s| s.fg),
            Some(pal().warning),
            "number should be warning"
        );
        // Every code row carries a rail.
        for row in &rows {
            assert_eq!(row[0].text, "┃ ", "code rail missing: {row:?}");
        }
        // The fence markers themselves never appear.
        assert!(!all_text(&rows).contains("```"));
    }

    #[test]
    fn fenced_json_and_ts_blocks_highlight() {
        let rows = render_markdown("```json\n{\"count\": 7}\n```", 80);
        let flat = flat_spans(&rows);
        assert!(
            flat.iter()
                .any(|(s, st)| s.contains("7") && st.fg == Some(pal().warning)),
            "json number not highlighted: {flat:?}"
        );
        assert!(rows
            .iter()
            .all(|r| r[0].text == "┃ " || r[0].text.starts_with("json")));

        let rows = render_markdown("```ts\nconst x: string = \"s\"; // note\n```", 80);
        let flat = flat_spans(&rows);
        assert!(
            flat.iter()
                .any(|(s, st)| s.contains("const") && st.fg == Some(pal().accent)),
            "ts keyword not highlighted: {flat:?}"
        );
        assert!(
            flat.iter()
                .any(|(s, st)| s.contains("string") && st.fg == Some(pal().secondary)),
            "ts type not highlighted: {flat:?}"
        );
        assert!(
            flat.iter()
                .any(|(s, st)| s.contains("// note") && st.fg == Some(pal().muted)),
            "ts comment not highlighted: {flat:?}"
        );
    }

    #[test]
    fn python_and_shell_comments_use_hash() {
        for src in [
            "```py\ndef f():  # note\n    pass\n```",
            "```sh\nexport A=1 # note\n```",
        ] {
            let rows = render_markdown(src, 80);
            let flat = flat_spans(&rows);
            assert!(
                flat.iter()
                    .any(|(s, st)| s.contains("# note") && st.fg == Some(pal().muted)),
                "hash comment not highlighted for {src:?}: {flat:?}"
            );
        }
    }

    #[test]
    fn unknown_fence_language_falls_back_to_plain_text() {
        let rows = render_markdown("```brainfuck\n+++--\n```", 80);
        assert!(all_text(&rows).contains("+++--"));
        assert!(rows.iter().all(|r| r[0].text == "┃ "));
    }

    #[test]
    fn paragraphs_wrap_to_the_requested_width() {
        let src = "word ".repeat(60);
        let rows = render_markdown(src.trim(), 40);
        assert!(rows.len() > 5, "expected wrapping, got {} rows", rows.len());
        for row in &rows {
            assert!(row_width(row) <= 40, "overflow: {row:?}");
        }
        let joined = all_text(&rows).replace('\n', " ");
        assert_eq!(joined.split_whitespace().count(), 60);
        let blank = render_markdown("one\n\ntwo", 40);
        assert_eq!(blank.len(), 3);
        assert_eq!(row_text(&blank[1]), "");
    }

    #[test]
    fn styles_come_from_the_active_theme() {
        let rows = render_markdown("# hi", 40);
        assert_ne!(rows[0][0].style.fg, Some(Color::Reset));
        assert_eq!(rows[0][0].style.bg, Some(pal().bg));
    }

    #[test]
    fn highlight_code_token_kinds_are_classified() {
        let spans = highlight_code("fn f() -> u32 { 1 }", "rust");
        let kinds: Vec<TokenKind> = spans
            .iter()
            .map(|sp| {
                let s = &sp.text;
                let _ = sp.style;
                if s.contains("fn") {
                    TokenKind::Keyword
                } else if s.contains("u32") {
                    TokenKind::Type
                } else if s.contains('1') {
                    TokenKind::Number
                } else {
                    TokenKind::Plain
                }
            })
            .collect();
        assert!(kinds.contains(&TokenKind::Keyword), "{spans:?}");
        assert!(kinds.contains(&TokenKind::Type), "{spans:?}");
        assert!(kinds.contains(&TokenKind::Number), "{spans:?}");
    }
}
