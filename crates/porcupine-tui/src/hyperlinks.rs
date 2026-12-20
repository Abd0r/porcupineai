//! OSC 8 clickable hyperlinks, a transient footer [`Toast`] and the floating
//! unread-lines pill used while the transcript is scrolled up.
//!
//! Everything in this module is pure & allocation-cheap so that it can be unit
//! tested without a terminal: [`find_links_in`] never touches the filesystem,
//! [`hyperlinks_enabled_from`] replaces the TTY probe, and [`Toast`] expiry is
//! evaluated against an injected [`Instant`].
//!
//! Rendering rules (wired in `draw.rs`, phase 2):
//! * OSC 8 escapes are emitted **only** for real TTY output — never into
//!   `TestBackend` snapshots — so [`hyperlinks_enabled`] returns `false`
//!   whenever stdout is not a terminal or `NO_HYPERLINKS=1` is set.
//! * A [`Toast`] is displayed on the footer line; `needs_animation_tick()` must
//!   only return `true` while `!toast.is_expired(now)` so an idle UI ticks at
//!   0.0% CPU.
//! * The pill text from [`unread_pill_text`] floats above the transcript while
//!   the user is scrolled up and new lines stream in.

use std::path::Path;
use std::time::{Duration, Instant};

/// Default toast lifetime (1.5 s).
pub const TOAST_DURATION: Duration = Duration::from_millis(1500);

/// A clickable span detected in a transcript line.
///
/// `start`/`end` are **byte** offsets into the line string: `start` inclusive,
/// `end` exclusive, so `&line[start..end]` is exactly the visible text that
/// should be wrapped in an OSC 8 escape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkSpan {
    pub start: usize,
    pub end: usize,
    pub uri: String,
}

/// File extensions that make a bare token (no `/` in it) a file path.
const KNOWN_EXTS: &[&str] = &[
    "rs",
    "ts",
    "tsx",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "json",
    "jsonl",
    "md",
    "toml",
    "yaml",
    "yml",
    "py",
    "go",
    "c",
    "h",
    "cc",
    "cpp",
    "hpp",
    "hh",
    "txt",
    "sh",
    "bash",
    "zsh",
    "css",
    "scss",
    "html",
    "xml",
    "sql",
    "lock",
    "cfg",
    "ini",
    "env",
    "gitignore",
];

/// Detect `https://`/`http://` URLs and local file paths in `line`, ordered by
/// `start`. Relative file paths are resolved against the current working
/// directory; see [`find_links_in`] for the pure variant.
pub fn find_links(line: &str) -> Vec<LinkSpan> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    find_links_in(line, &cwd)
}

/// Same as [`find_links`] but resolves relative file paths against `cwd`.
///
/// The scan is lexical: `.`/`..` components are normalised without requiring
/// the path to exist, and no filesystem access is performed.
///
/// Rules:
/// * URLs are matched first (`https://` / `http://` + non-whitespace,
///   non-quote/angle/backtick characters) and their ranges are reserved, so
///   path-looking text *inside* a URL (or inside its trailing punctuation) can
///   never produce a second, overlapping span.
/// * A path token is delimited by whitespace and by `()[]{}<>"'` and `` ` ``
///   (commas/semicolons/colons belong to the token and are trimmed as
///   trailing punctuation). It must contain at least one `/` or carry one of
///   [`KNOWN_EXTS`] as its extension.
/// * An optional `:line` or `:line:col` suffix is *part of the displayed
///   span* (so `src/main.rs:42` is clickable in full) but is stripped when
///   building the `file://` URI.
pub fn find_links_in(line: &str, cwd: &Path) -> Vec<LinkSpan> {
    let bytes = line.as_bytes();
    let mut spans: Vec<LinkSpan> = Vec::new();
    let mut reserved: Vec<(usize, usize)> = Vec::new();

    // 1. URLs first — they own their byte ranges.
    let mut i = 0;
    while i < bytes.len() {
        if let Some((start, end, scheme_len)) = url_at(bytes, i) {
            let raw = &line[start..end];
            let (trimmed_end, reserved_end) = trim_url_end(raw, start);
            if trimmed_end > start + scheme_len {
                spans.push(LinkSpan {
                    start,
                    end: trimmed_end,
                    uri: line[start..trimmed_end].to_string(),
                });
                // Reserve the URL plus any `*`/`_` emphasis markers hugging it,
                // on both sides: `**https://x.test/a**` must not leave a
                // `//x.test/a` tail to be re-read as a path below.
                let mut res_start = start;
                let mut res_end = reserved_end.max(trimmed_end);
                while res_start > 0 && matches!(bytes[res_start - 1], b'*' | b'_') {
                    res_start -= 1;
                }
                while res_end < bytes.len() && matches!(bytes[res_end], b'*' | b'_') {
                    res_end += 1;
                }
                reserved.push((res_start, res_end));
                i = trimmed_end;
                continue;
            }
        }
        i += 1;
    }

    // 2. Then workspace file paths, skipping anything already claimed by a URL.
    let mut i = 0;
    while i < bytes.len() {
        if let Some((_rs, re)) = reserved.iter().find(|(s, e)| i >= *s && i < *e).copied() {
            i = re;
            continue;
        }
        if let Some((tok_start, tok_end)) = token_at(line, i) {
            let token = &line[tok_start..tok_end];
            if let Some(uri) = path_uri(token, cwd) {
                spans.push(LinkSpan {
                    start: tok_start,
                    end: tok_end,
                    uri,
                });
            }
            // Skip the *whole* raw run, not just the trimmed token, so that a
            // token which failed to qualify cannot be re-entered mid-word and
            // match a suffix (e.g. the `//x.test/a` tail of an emphasised URL).
            i = raw_run_end(line, tok_start);
            continue;
        }
        i += 1;
    }

    spans.sort_by_key(|s| (s.start, s.end));
    spans
}

/// Byte length of a `https://` or `http://` scheme starting at `i`, if any.
/// The scheme must start at a delimiter boundary so that URL-looking text in
/// the middle of a word (or inside a file path) is not treated as a scheme.
fn scheme_at(bytes: &[u8], i: usize) -> Option<usize> {
    let rest = bytes.get(i..)?;
    if !at_scheme_boundary(bytes, i) {
        return None;
    }
    let len = if rest.starts_with(b"https://") {
        8
    } else if rest.starts_with(b"http://") {
        7
    } else {
        return None;
    };
    Some(len)
}

/// `true` when a URL scheme may begin at `i`: at the start of the line, right
/// after a delimiter, or right after `*`/`_` markdown emphasis markers that sit
/// at a delimiter themselves (`**https://…**`).
fn at_scheme_boundary(bytes: &[u8], i: usize) -> bool {
    let mut j = i;
    while let Some(prev) = j.checked_sub(1).map(|p| bytes[p]) {
        if matches!(prev, b'*' | b'_') {
            j -= 1;
            continue;
        }
        return is_boundary(prev);
    }
    true
}

/// Find a URL starting at `i`. Returns `(start, tentative_end, scheme_len)`.
///
/// A URL may start right after a delimiter — so `(https://x.test/a)` is still a
/// link and the trailing `)` can be balanced away by [`trim_url_end`].
fn url_at(bytes: &[u8], i: usize) -> Option<(usize, usize, usize)> {
    let scheme_len = scheme_at(bytes, i)?;
    let start = i;

    let mut end = start + scheme_len;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_whitespace() || matches!(b, b'"' | b'<' | b'`' | b'\'' | b'>') {
            break;
        }
        // A nested scheme start terminates the previous URL: `https://ahttps://b`.
        if end > start + scheme_len && scheme_at(bytes, end).is_some() {
            break;
        }
        end += 1;
    }
    if end <= start + scheme_len {
        None
    } else {
        Some((start, end, scheme_len))
    }
}

/// `true` when `b` can only appear *between* tokens (so a token may start after it).
fn is_boundary(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'(' | b'[' | b'{' | b'<' | b'"' | b'\'' | b'`' | b',' | b';' | b':' | b'='
        )
}

/// Trim trailing punctuation from a raw URL candidate.
/// Returns `(trimmed_end, reserved_end)`; both are byte offsets into the line.
/// Trailing `*`/`_` markdown emphasis is trimmed like other punctuation, so it
/// is never re-parsed as a path fragment either.
fn trim_url_end(raw: &str, start: usize) -> (usize, usize) {
    let mut end = raw.len();
    while let Some(ch) = raw[..end].chars().next_back() {
        let cut = match ch {
            // `*` / `_` are markdown emphasis, never part of a URL.
            '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_' => true,
            ')' => count_char(&raw[..end], ')') > count_char(&raw[..end], '('),
            ']' => count_char(&raw[..end], ']') > count_char(&raw[..end], '['),
            '}' => count_char(&raw[..end], '}') > count_char(&raw[..end], '{'),
            _ => false,
        };
        if cut {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    (start + end, start + end)
}

fn count_char(s: &str, needle: char) -> usize {
    s.chars().filter(|c| *c == needle).count()
}

/// `true` when a path token may start at `i` (start of line or right after a
/// delimiter) and `bytes[i]` can begin a path.
fn token_start_ok(bytes: &[u8], i: usize) -> bool {
    let current = bytes[i];
    let first_ok = current.is_ascii_alphanumeric() || matches!(current, b'.' | b'/' | b'~');
    if !first_ok {
        return false;
    }
    match i.checked_sub(1).map(|p| bytes[p]) {
        None => true,
        // `=` is intentionally excluded: `--config=x.toml` is a flag, not a path.
        Some(prev) => is_boundary(prev) && prev != b'=',
    }
}

/// Read the raw token starting at `i` (inclusive of punctuation that is trimmed
/// later). Returns `(token_start, token_end)`.
fn token_at(line: &str, i: usize) -> Option<(usize, usize)> {
    let bytes = line.as_bytes();
    if i >= bytes.len() || !token_start_ok(bytes, i) {
        return None;
    }
    let mut end = i;
    while end < bytes.len() {
        let b = bytes[end];
        // `*` and `_` are markdown emphasis markers, never path characters.
        if b.is_ascii_whitespace()
            || matches!(
                b,
                b'(' | b')'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'<'
                    | b'>'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'*'
                    | b'_'
            )
        {
            break;
        }
        end += 1;
    }
    // Trailing punctuation that is never part of a path. A trailing `.rs:`
    // must keep the `:42`-style suffix intact, so a `:` is only trimmed when
    // nothing numeric follows it.
    while end > i {
        let ch = line[i..end].chars().next_back().unwrap();
        if matches!(ch, '.' | ',' | ';' | ':' | '!' | '?' | '*' | '_') {
            end -= ch.len_utf8();
        } else {
            break;
        }
    }
    if end > i {
        Some((i, end))
    } else {
        None
    }
}

/// End byte of the raw whitespace/delimiter-delimited run containing `start`
/// (the region [`token_at`] considers), used to advance past a rejected token.
fn raw_run_end(line: &str, start: usize) -> usize {
    let bytes = line.as_bytes();
    let mut end = start;
    while end < bytes.len() {
        let b = bytes[end];
        if b.is_ascii_whitespace()
            || matches!(
                b,
                b'(' | b')'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'<'
                    | b'>'
                    | b'"'
                    | b'\''
                    | b'`'
                    | b'*'
                    | b'_'
            )
        {
            break;
        }
        end += 1;
    }
    end.max(start + 1)
}

/// Build a `file://` URI for a path token, or `None` when the token is not a
/// path. The returned URI points at the path portion (any `:line[:col]` suffix
/// is stripped).
fn path_uri(token: &str, cwd: &Path) -> Option<String> {
    let (path_part, _line, _col) = split_line_suffix(token);
    if path_part.is_empty() {
        return None;
    }

    // A leading `-` is a CLI flag, never a path (`--config=x.toml`).
    if path_part.starts_with('-') || path_part.ends_with('/') && path_part == "/" {
        return None;
    }

    let has_slash = path_part.contains('/');
    if !has_slash {
        // Bare token without a separator: only a plain `stem.ext` with a known
        // extension qualifies, and never when a `:line` suffix is present
        // (that would make numeric prose like `3.14` ambiguous).
        if split_line_suffix(token).1.is_some() {
            return None;
        }
        let (stem, ext) = path_part.rsplit_once('.')?;
        if stem.is_empty() || !KNOWN_EXTS.contains(&ext.to_ascii_lowercase().as_str()) {
            return None;
        }
    } else if path_part.ends_with('/') {
        return None;
    } else if let Some(rest) = path_part.strip_prefix('/') {
        // Reject single-segment `/command` tokens (e.g. `/view`, `/help`) unless
        // they have a second path segment (`/tmp/foo`) or a file extension.
        if !rest.contains('/') && !rest.contains('.') {
            return None;
        }
    } else {
        // Reject prose ratios/units (`ms/frame`, `and/or`, `0/3`, `↑/↓`) unless
        // the path explicitly starts with `./`/`../`, has a `:line` suffix, or
        // ends with a dotted filename (`src/main.rs`).
        let last_seg = path_part.rsplit('/').next().unwrap_or("");
        let has_ext = last_seg
            .rsplit_once('.')
            .map(|(s, e)| !s.is_empty() && !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or(false);
        let explicit_rel = path_part.starts_with("./") || path_part.starts_with("../");
        if !explicit_rel && !has_ext && split_line_suffix(token).1.is_none() {
            return None;
        }
    }

    let absolute = if path_part.starts_with('/') {
        normalize_lexical(path_part)
    } else {
        let joined = cwd.join(path_part);
        normalize_lexical(&joined.to_string_lossy())
    };
    Some(format!("file://{absolute}"))
}

/// Split an optional trailing `:line` or `:line:col` (all digits) from a path.
/// Returns `(path, line, col)`.
fn split_line_suffix(token: &str) -> (&str, Option<&str>, Option<&str>) {
    let mut rest = token;
    let mut col = None;
    let mut line = None;

    if let Some((head, last)) = rest.rsplit_once(':') {
        if !last.is_empty() && last.bytes().all(|b| b.is_ascii_digit()) {
            if let Some((head2, prev)) = head.rsplit_once(':') {
                if !prev.is_empty() && prev.bytes().all(|b| b.is_ascii_digit()) {
                    rest = head2;
                    line = Some(prev);
                    col = Some(last);
                    return (rest, line, col);
                }
            }
            rest = head;
            line = Some(last);
        }
    }
    (rest, line, col)
}

/// Normalise `.` and `..` components purely lexically (no filesystem access).
fn normalize_lexical(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if let Some(last) = out.last() {
                    if *last != ".." {
                        out.pop();
                        continue;
                    }
                }
                if !absolute {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    let joined = out.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

/// Wrap `text` in an OSC 8 hyperlink using the BEL terminator:
/// `\x1b]8;;<uri>\x07<text>\x1b]8;;\x07`.
///
/// `\x1b`, `\x07`, `\n` and `\r` are stripped from the URI so a hostile link
/// target cannot break out of the escape sequence.
pub fn osc8_wrap(text: &str, uri: &str) -> String {
    let clean: String = uri
        .chars()
        .filter(|c| !matches!(c, '\x1b' | '\x07' | '\n' | '\r'))
        .collect();
    format!("\x1b]8;;{clean}\x07{text}\x1b]8;;\x07")
}

/// True when OSC 8 hyperlinks should be emitted: only on real TTYs and unless
/// `NO_HYPERLINKS=1`. Cached per process so 120 FPS redraws never call
/// `env::var` or `isatty` on every frame.
pub fn hyperlinks_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        use std::io::IsTerminal;
        let no_hyperlinks = std::env::var("NO_HYPERLINKS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        hyperlinks_enabled_from(std::io::stdout().is_terminal(), no_hyperlinks)
    })
}

/// Pure helper for [`hyperlinks_enabled`], testable without a terminal.
pub fn hyperlinks_enabled_from(is_tty: bool, no_hyperlinks: bool) -> bool {
    is_tty && !no_hyperlinks
}

/// A transient footer toast that auto-expires.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub text: String,
    pub expires_at: Instant,
}

impl Toast {
    /// A toast that lives for [`TOAST_DURATION`] (1.5 s) from now.
    pub fn new(text: impl Into<String>) -> Self {
        Self::with_duration(text, TOAST_DURATION)
    }

    /// A toast with an explicit lifetime.
    pub fn with_duration(text: impl Into<String>, duration: Duration) -> Self {
        Self {
            text: text.into(),
            expires_at: Instant::now() + duration,
        }
    }

    /// `true` once `now` has reached `expires_at`.
    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at
    }

    /// Time left before expiry, saturating at zero.
    pub fn remaining(&self, now: Instant) -> Duration {
        self.expires_at.saturating_duration_since(now)
    }
}

/// Text for the floating unread-lines pill shown while scrolled up:
/// `↓ N new · End`, or an empty string when there is nothing new.
pub fn unread_pill_text(new_lines: usize) -> String {
    if new_lines == 0 {
        String::new()
    } else {
        format!("↓ {new_lines} new · End")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `(visible text, uri)` pairs for a line resolved against `/work`.
    fn spans(line: &str) -> Vec<(String, String)> {
        find_links_in(line, Path::new("/work"))
            .into_iter()
            .map(|s| (line[s.start..s.end].to_string(), s.uri))
            .collect()
    }

    // ---------- URLs ----------

    #[test]
    fn detects_plain_https() {
        let out = spans("see https://example.com/a now");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "https://example.com/a");
        assert_eq!(out[0].1, "https://example.com/a");
    }

    #[test]
    fn detects_plain_http() {
        let out = spans("open http://example.com/b please");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "http://example.com/b");
    }

    #[test]
    fn trims_trailing_punctuation() {
        for (line, expect) in [
            ("go https://x.test/a.", "https://x.test/a"),
            ("go https://x.test/a,", "https://x.test/a"),
            ("go https://x.test/a;", "https://x.test/a"),
            ("go https://x.test/a:", "https://x.test/a"),
            ("is it https://x.test/a?", "https://x.test/a"),
            ("wow https://x.test/a!", "https://x.test/a"),
        ] {
            let out = spans(line);
            assert_eq!(out.len(), 1, "line: {line}");
            assert_eq!(out[0].0, expect, "line: {line}");
        }
    }

    #[test]
    fn keeps_balanced_parens() {
        let out = spans("https://en.wikipedia.org/wiki/Foo_(bar)");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "https://en.wikipedia.org/wiki/Foo_(bar)");
        assert_eq!(out[0].1, "https://en.wikipedia.org/wiki/Foo_(bar)");

        // Trailing sentence period after a balanced paren still trims.
        let out = spans("see https://en.wikipedia.org/wiki/Foo_(bar).");
        assert_eq!(out[0].0, "https://en.wikipedia.org/wiki/Foo_(bar)");
    }

    #[test]
    fn strips_unmatched_closing_paren() {
        let out = spans("(https://x.test/a)");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "https://x.test/a");
        assert_eq!(out[0].1, "https://x.test/a");
    }

    #[test]
    fn url_at_start_and_end_of_line() {
        let out = spans("https://x.test/start is here");
        assert_eq!(out[0].0, "https://x.test/start");
        let line = "and it ends here https://x.test/end";
        let out = spans(line);
        assert_eq!(out[0].0, "https://x.test/end");
        assert_eq!(out[0].0.len() + "and it ends here ".len(), line.len());
    }

    #[test]
    fn url_with_query_and_fragment() {
        let url = "https://x.test/p?q=1&r=2#frag";
        let out = spans(format!("open {url} please").as_str());
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, url);
        assert_eq!(out[0].1, url);
    }

    #[test]
    fn two_urls_ordered_and_non_overlapping() {
        let line = "a https://one.test/1 b http://two.test/2 c";
        let full = find_links_in(line, Path::new("/w"));
        assert_eq!(full.len(), 2);
        assert_eq!(&line[full[0].start..full[0].end], "https://one.test/1");
        assert_eq!(&line[full[1].start..full[1].end], "http://two.test/2");
        assert!(full[0].start < full[1].start);
        assert!(full[0].end <= full[1].start);
    }

    #[test]
    fn url_trailing_markdown_emphasis_not_reparsed_as_path() {
        let out = spans("**https://x.test/a**");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "https://x.test/a");
    }

    // ---------- file paths ----------

    #[test]
    fn path_with_line_suffix() {
        let out = spans("error at src/main.rs:42 here");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "src/main.rs:42");
        assert_eq!(out[0].1, "file:///work/src/main.rs");
    }

    #[test]
    fn path_with_line_and_col() {
        let out = spans("./a/b.py:1:2");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "./a/b.py:1:2");
        assert_eq!(out[0].1, "file:///work/a/b.py");
    }

    #[test]
    fn absolute_path_without_suffix() {
        let out = spans("see /tmp/x.rs for details");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "/tmp/x.rs");
        assert_eq!(out[0].1, "file:///tmp/x.rs");
    }

    #[test]
    fn absolute_path_with_line_and_col() {
        let out = spans("/abs/path/file.py:10:5");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "/abs/path/file.py:10:5");
        assert_eq!(out[0].1, "file:///abs/path/file.py");
    }

    #[test]
    fn bare_known_ext_path() {
        let out = spans("edit main.rs please");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "main.rs");
        assert_eq!(out[0].1, "file:///work/main.rs");
    }

    #[test]
    fn crate_relative_path() {
        let out = spans("crates/foo/src/lib.rs");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "crates/foo/src/lib.rs");
        assert_eq!(out[0].1, "file:///work/crates/foo/src/lib.rs");
    }

    #[test]
    fn unknown_ext_and_prose_not_matched() {
        assert!(spans("foo.bar is not a path").is_empty());
        assert!(spans("pi is 3.14 today").is_empty());
        assert!(spans("e.g. this thing").is_empty());
        assert!(spans("version 1.2.3").is_empty());
        assert!(spans("just bare words here").is_empty());
        assert!(spans("a dot in the middle . here").is_empty());
    }

    #[test]
    fn path_inside_url_is_suppressed() {
        let out = spans("see https://github.com/foo/bar/main.rs now");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "https://github.com/foo/bar/main.rs");
    }

    #[test]
    fn url_then_real_path_both_found() {
        let out = spans("https://x.test/a and src/lib.rs too");
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].0, "https://x.test/a");
        assert_eq!(out[1].0, "src/lib.rs");
        assert_eq!(out[1].1, "file:///work/src/lib.rs");
    }

    #[test]
    fn path_in_backticks_matched() {
        let out = spans("run `src/lib.rs` now");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "src/lib.rs");
        assert_eq!(out[0].1, "file:///work/src/lib.rs");
    }

    #[test]
    fn trailing_comma_after_path_trimmed() {
        let out = spans("changed src/main.rs, and more");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "src/main.rs");
    }

    #[test]
    fn path_in_parentheses() {
        let out = spans("see (src/main.rs)");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "src/main.rs");
    }

    #[test]
    fn normalizes_dot_and_dot_dot() {
        let out = spans("../a/./b/c.rs");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "../a/./b/c.rs");
        assert_eq!(out[0].1, "file:///a/b/c.rs");
    }

    #[test]
    fn flag_like_tokens_are_not_paths() {
        assert!(spans("--config=x.toml").is_empty());
    }

    #[test]
    fn empty_and_whitespace_lines() {
        assert!(spans("").is_empty());
        assert!(spans("   ").is_empty());
    }

    #[test]
    fn spans_slice_line_exactly() {
        let line = "err in src/main.rs:42 and https://x.test/a, ok";
        let found = find_links_in(line, Path::new("/w"));
        assert_eq!(found.len(), 2);
        assert_eq!(&line[found[0].start..found[0].end], "src/main.rs:42");
        assert_eq!(&line[found[1].start..found[1].end], "https://x.test/a");
    }

    #[test]
    fn byte_offsets_are_utf8_safe_with_leading_glyphs() {
        let line = "→ src/main.rs:7 ok";
        let found = find_links_in(line, Path::new("/w"));
        assert_eq!(found.len(), 1);
        assert_eq!(&line[found[0].start..found[0].end], "src/main.rs:7");
    }

    // ---------- OSC 8 ----------

    #[test]
    fn osc8_wrap_exact_bytes() {
        assert_eq!(
            osc8_wrap("text", "https://x"),
            "\x1b]8;;https://x\x07text\x1b]8;;\x07"
        );
        assert_eq!(
            osc8_wrap("t", "https://x").as_bytes(),
            b"\x1b]8;;https://x\x07t\x1b]8;;\x07"
        );
    }

    #[test]
    fn osc8_wrap_strips_control_chars_from_uri() {
        assert_eq!(
            osc8_wrap("t", "https://x\x1b\x07\n\r/y"),
            "\x1b]8;;https://x/y\x07t\x1b]8;;\x07"
        );
    }

    // ---------- enablement ----------

    #[test]
    fn hyperlinks_enabled_matrix() {
        assert!(!hyperlinks_enabled_from(false, false));
        assert!(!hyperlinks_enabled_from(true, true));
        assert!(hyperlinks_enabled_from(true, false));
        assert!(!hyperlinks_enabled_from(false, true));
    }

    // ---------- toast ----------

    #[test]
    fn toast_default_lifetime() {
        let toast = Toast::new("saved");
        let now = Instant::now();
        assert_eq!(toast.text, "saved");
        let remaining = toast.remaining(now);
        assert!(remaining > Duration::from_millis(1300), "{remaining:?}");
        assert!(remaining <= TOAST_DURATION, "{remaining:?}");
        assert!(!toast.is_expired(now));
        assert_eq!(TOAST_DURATION, Duration::from_millis(1500));
    }

    #[test]
    fn toast_zero_duration_expires_immediately() {
        let toast = Toast::with_duration("bye", Duration::ZERO);
        assert!(toast.is_expired(Instant::now()));
        assert_eq!(toast.remaining(Instant::now()), Duration::ZERO);
    }

    #[test]
    fn toast_expiry_boundary() {
        let toast = Toast::with_duration("hi", Duration::from_millis(50));
        let at = toast.expires_at;
        assert!(!toast.is_expired(at - Duration::from_millis(1)));
        assert!(toast.is_expired(at));
        assert!(toast.is_expired(at + Duration::from_millis(1)));
    }

    #[test]
    fn toast_remaining_saturates_to_zero() {
        let toast = Toast::with_duration("hi", Duration::from_millis(10));
        let late = toast.expires_at + Duration::from_secs(5);
        assert_eq!(toast.remaining(late), Duration::ZERO);
    }

    // ---------- unread pill ----------

    #[test]
    fn pill_text() {
        assert_eq!(unread_pill_text(1), "↓ 1 new · End");
        assert_eq!(unread_pill_text(42), "↓ 42 new · End");
        assert_eq!(unread_pill_text(0), "");
    }
}
