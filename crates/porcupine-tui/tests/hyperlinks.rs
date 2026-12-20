//! Integration tests for `porcupine_tui::hyperlinks`:
//! OSC 8 link detection, the escape wrapper, TTY gating, `Toast` expiry and the
//! floating unread-lines pill.
//!
//! Every assertion here goes through the public API only — the same surface
//! `draw.rs` / `app.rs` will use in phase 2.

use std::path::Path;
use std::time::{Duration, Instant};

use porcupine_tui::hyperlinks::{
    find_links, find_links_in, hyperlinks_enabled, hyperlinks_enabled_from, osc8_wrap,
    unread_pill_text, LinkSpan, Toast, TOAST_DURATION,
};

/// A stand-in workspace root so the tests never depend on the real CWD.
const CWD: &str = "/work/repo";

fn cwd() -> &'static Path {
    Path::new(CWD)
}

/// `(visible text, uri)` for every span in `line`, resolved against [`CWD`].
fn found(line: &str) -> Vec<(String, String)> {
    find_links_in(line, cwd())
        .into_iter()
        .map(|s| (line[s.start..s.end].to_string(), s.uri))
        .collect()
}

/// Just the visible texts of the spans in `line`.
fn texts(line: &str) -> Vec<String> {
    found(line).into_iter().map(|(t, _)| t).collect()
}

// ---------------------------------------------------------------- URLs

#[test]
fn url_simple_https() {
    let out = found("read https://example.com/docs today");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "https://example.com/docs");
    assert_eq!(out[0].1, "https://example.com/docs");
}

#[test]
fn url_simple_http() {
    let out = found("fetch http://example.com/docs");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "http://example.com/docs");
}

#[test]
fn url_with_query_and_fragment() {
    let url = "https://example.com/s?q=rust+cli&page=2#section-3";
    let out = found(&format!("see {url} for details"));
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, url);
    assert_eq!(out[0].1, url);
}

#[test]
fn url_trailing_punctuation_is_stripped() {
    for (line, expect) in [
        ("see https://x.test/a.", "https://x.test/a"),
        ("see https://x.test/a,", "https://x.test/a"),
        ("see https://x.test/a;", "https://x.test/a"),
        ("see https://x.test/a:", "https://x.test/a"),
        ("see https://x.test/a!", "https://x.test/a"),
        ("is it https://x.test/a?", "https://x.test/a"),
    ] {
        let out = found(line);
        assert_eq!(out.len(), 1, "line: {line}");
        assert_eq!(out[0].0, expect, "line: {line}");
        assert_eq!(out[0].1, expect, "line: {line}");
    }
}

#[test]
fn url_keeps_balanced_closing_paren() {
    let out = found("https://en.wikipedia.org/wiki/Foo_(bar)");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "https://en.wikipedia.org/wiki/Foo_(bar)");
    // A sentence period after the balanced paren is still trimmed.
    let out = found("https://en.wikipedia.org/wiki/Foo_(bar).");
    assert_eq!(out[0].0, "https://en.wikipedia.org/wiki/Foo_(bar)");
}

#[test]
fn url_strips_unmatched_closing_paren() {
    let out = found("(https://x.test/a)");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "https://x.test/a");
    assert_eq!(out[0].1, "https://x.test/a");

    let both = "see (https://x.test/a) and (https://y.test/b)";
    assert_eq!(
        texts(both),
        vec![
            "https://x.test/a".to_string(),
            "https://y.test/b".to_string()
        ]
    );
}

#[test]
fn url_at_start_of_line() {
    let line = "https://x.test/start then words";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].start, 0);
    assert_eq!(&line[spans[0].start..spans[0].end], "https://x.test/start");
}

#[test]
fn url_at_end_of_line() {
    let line = "words then https://x.test/end";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 1);
    assert_eq!(&line[spans[0].start..spans[0].end], "https://x.test/end");
    assert_eq!(spans[0].end, line.len());
}

#[test]
fn two_urls_in_one_line_ordered_by_start() {
    let line = "first https://one.test/a then http://two.test/b last";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 2);
    assert_eq!(&line[spans[0].start..spans[0].end], "https://one.test/a");
    assert_eq!(&line[spans[1].start..spans[1].end], "http://two.test/b");
    assert!(spans[0].start < spans[1].start, "ordered by start");
    assert!(spans[0].end <= spans[1].start, "spans must not overlap");
}

// ---------------------------------------------------------------- file paths

#[test]
fn path_with_line_suffix_points_at_path_not_suffix() {
    let out = found("panic at src/main.rs:42 inside main");
    assert_eq!(out.len(), 1);
    // The clickable text covers the whole token including `:42`.
    assert_eq!(out[0].0, "src/main.rs:42");
    // The URI points at the path portion only.
    assert_eq!(out[0].1, "file:///work/repo/src/main.rs");
}

#[test]
fn relative_dot_path_with_line_and_col() {
    let out = found("./a/b.py:1:2");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "./a/b.py:1:2");
    assert_eq!(out[0].1, "file:///work/repo/a/b.py");
}

#[test]
fn absolute_path() {
    let out = found("see /tmp/x.rs for details");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "/tmp/x.rs");
    assert_eq!(out[0].1, "file:///tmp/x.rs");
}

#[test]
fn absolute_path_with_line_and_col() {
    let out = found("/abs/path/file.py:10:5");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "/abs/path/file.py:10:5");
    assert_eq!(out[0].1, "file:///abs/path/file.py");
}

#[test]
fn bare_known_extension_path() {
    let out = found("edit main.rs then save");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "main.rs");
    assert_eq!(out[0].1, "file:///work/repo/main.rs");
}

#[test]
fn nested_relative_path() {
    let out = found("changed crates/foo/src/lib.rs today");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "crates/foo/src/lib.rs");
    assert_eq!(out[0].1, "file:///work/repo/crates/foo/src/lib.rs");
}

#[test]
fn unknown_extension_is_not_a_link() {
    assert!(found("foo.bar is just a name").is_empty());
    assert!(found("release v1.2.3 shipped").is_empty());
}

#[test]
fn numeric_and_prose_dots_are_not_links() {
    assert!(found("pi is roughly 3.14 today").is_empty());
    assert!(found("e.g. this is prose").is_empty());
    assert!(found("see the bare word here").is_empty());
}

#[test]
fn path_inside_url_is_suppressed() {
    let out = found("see https://github.com/foo/bar/main.rs now");
    assert_eq!(out.len(), 1, "only the URL is a link");
    assert_eq!(out[0].0, "https://github.com/foo/bar/main.rs");
    assert_eq!(out[0].1, "https://github.com/foo/bar/main.rs");
}

#[test]
fn url_and_real_path_in_same_line_both_found() {
    let line = "https://x.test/a and src/lib.rs too";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 2);
    assert_eq!(&line[spans[0].start..spans[0].end], "https://x.test/a");
    assert_eq!(&line[spans[1].start..spans[1].end], "src/lib.rs");
    assert_eq!(spans[1].uri, "file:///work/repo/src/lib.rs");
    assert!(spans[0].end <= spans[1].start);
}

#[test]
fn path_inside_backticks_is_matched() {
    let out = found("run `src/lib.rs` to build");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "src/lib.rs");
    assert_eq!(out[0].1, "file:///work/repo/src/lib.rs");
}

#[test]
fn punctuation_after_path_is_trimmed() {
    let out = found("touched src/main.rs, then left");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "src/main.rs");

    let out = found("touched src/main.rs.");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "src/main.rs");
}

#[test]
fn path_in_parentheses() {
    let out = found("see (src/main.rs) please");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].0, "src/main.rs");
}

#[test]
fn slash_token_is_a_path_but_bare_word_and_prose_ratios_are_not() {
    assert_eq!(texts("./a/b"), vec!["./a/b".to_string()]);
    assert_eq!(texts("src/main.rs"), vec!["src/main.rs".to_string()]);
    assert!(found("x").is_empty());
    assert!(found("ms/frame").is_empty());
    assert!(found("/view").is_empty());
}

// ---------------------------------------------------------------- span shape

#[test]
fn spans_are_ordered_and_non_overlapping() {
    let line = "src/main.rs:42 mid https://x.test/a tail ./b.py";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 3);
    for pair in spans.windows(2) {
        assert!(
            pair[0].end <= pair[1].start,
            "spans must not overlap: {pair:?}"
        );
    }
    assert_eq!(&line[spans[0].start..spans[0].end], "src/main.rs:42");
    assert_eq!(&line[spans[1].start..spans[1].end], "https://x.test/a");
    assert_eq!(&line[spans[2].start..spans[2].end], "./b.py");
}

#[test]
fn byte_offsets_are_utf8_safe() {
    let line = "→ src/main.rs:7 ✓";
    let spans = find_links_in(line, cwd());
    assert_eq!(spans.len(), 1);
    // Slicing by the reported byte offsets must not panic and must yield the token.
    assert_eq!(&line[spans[0].start..spans[0].end], "src/main.rs:7");
}

#[test]
fn empty_and_blank_lines_have_no_links() {
    assert!(find_links_in("", cwd()).is_empty());
    assert!(find_links_in("   \t  ", cwd()).is_empty());
}

#[test]
fn find_links_resolves_against_process_cwd() {
    // `find_links` is the CWD-resolving wrapper; it must agree with
    // `find_links_in` when given the same directory.
    let here = std::env::current_dir().expect("cwd");
    let line = "src/main.rs:1";
    let via_wrapper: Vec<LinkSpan> = find_links(line);
    let via_explicit: Vec<LinkSpan> = find_links_in(line, &here);
    assert_eq!(via_wrapper, via_explicit);
    assert_eq!(via_wrapper.len(), 1);
    assert!(
        via_wrapper[0].uri.starts_with("file:///"),
        "{}",
        via_wrapper[0].uri
    );
    assert!(via_wrapper[0].uri.ends_with("/src/main.rs"));
}

// ---------------------------------------------------------------- OSC 8

#[test]
fn osc8_wrap_exact_byte_string() {
    let wrapped = osc8_wrap("text", "https://x");
    assert_eq!(wrapped, "\x1b]8;;https://x\x07text\x1b]8;;\x07");
    assert_eq!(wrapped.as_bytes(), b"\x1b]8;;https://x\x07text\x1b]8;;\x07");
}

#[test]
fn osc8_wrap_strips_control_chars_from_uri() {
    let wrapped = osc8_wrap("t", "https://x\x1b\x07\n\r/y");
    assert_eq!(wrapped, "\x1b]8;;https://x/y\x07t\x1b]8;;\x07");
    assert!(!wrapped.contains('\n'));
    assert!(!wrapped.contains('\r'));
}

#[test]
fn osc8_wrap_keeps_text_verbatim() {
    let wrapped = osc8_wrap("src/main.rs:42", "file:///w/src/main.rs");
    assert_eq!(
        wrapped,
        "\x1b]8;;file:///w/src/main.rs\x07src/main.rs:42\x1b]8;;\x07"
    );
}

// ---------------------------------------------------------------- enablement

#[test]
fn hyperlinks_enabled_from_matrix() {
    assert!(!hyperlinks_enabled_from(false, false));
    assert!(!hyperlinks_enabled_from(true, true));
    assert!(hyperlinks_enabled_from(true, false));
    assert!(!hyperlinks_enabled_from(false, true));
}

#[test]
fn hyperlinks_enabled_never_panics() {
    // In a test harness stdout is not a TTY, so this must be false; the point
    // of the assertion is only that the probe is callable without a terminal.
    let _ = hyperlinks_enabled();
}

// ---------------------------------------------------------------- Toast

#[test]
fn toast_new_sets_text_and_default_lifetime() {
    let before = Instant::now();
    let toast = Toast::new("copied to clipboard");
    let after = Instant::now();

    assert_eq!(toast.text, "copied to clipboard");
    assert_eq!(TOAST_DURATION, Duration::from_millis(1500));
    assert!(toast.expires_at >= before + TOAST_DURATION);
    assert!(toast.expires_at <= after + TOAST_DURATION);
}

#[test]
fn toast_new_remaining_is_close_to_full_duration() {
    let toast = Toast::new("saved");
    let now = Instant::now();
    let remaining = toast.remaining(now);
    assert!(
        remaining > Duration::from_millis(1300),
        "remaining: {remaining:?}"
    );
    assert!(remaining <= TOAST_DURATION, "remaining: {remaining:?}");
    assert!(!toast.is_expired(now));
}

#[test]
fn toast_accepts_owned_and_borrowed_text() {
    assert_eq!(Toast::new("owned".to_string()).text, "owned");
    assert_eq!(Toast::new("borrowed").text, "borrowed");
}

#[test]
fn toast_with_duration_zero_expires_immediately() {
    let toast = Toast::with_duration("gone", Duration::ZERO);
    assert!(toast.is_expired(Instant::now()));
    assert_eq!(toast.remaining(Instant::now()), Duration::ZERO);
}

#[test]
fn toast_is_expired_boundary() {
    let toast = Toast::with_duration("hi", Duration::from_millis(50));
    let at = toast.expires_at;
    // Before the deadline: still alive.
    assert!(!toast.is_expired(at - Duration::from_millis(1)));
    // Exactly at the deadline: expired (now >= expires_at).
    assert!(toast.is_expired(at));
    // After: expired.
    assert!(toast.is_expired(at + Duration::from_millis(1)));
}

#[test]
fn toast_remaining_saturates_at_zero() {
    let toast = Toast::with_duration("hi", Duration::from_millis(10));
    let way_late = toast.expires_at + Duration::from_secs(60);
    assert_eq!(toast.remaining(way_late), Duration::ZERO);
    assert_eq!(toast.remaining(toast.expires_at), Duration::ZERO);
    // Never wraps around to a huge value.
    assert!(toast.remaining(way_late) < Duration::from_secs(1));
}

#[test]
fn toast_remaining_decreases_monotonically() {
    let toast = Toast::with_duration("tick", Duration::from_secs(2));
    let t0 = Instant::now();
    let t1 = t0 + Duration::from_millis(500);
    assert!(toast.remaining(t1) < toast.remaining(t0));
}

// ---------------------------------------------------------------- unread pill

#[test]
fn unread_pill_text_for_one_new_line() {
    assert_eq!(unread_pill_text(1), "↓ 1 new · End");
}

#[test]
fn unread_pill_text_for_many_new_lines() {
    assert_eq!(unread_pill_text(42), "↓ 42 new · End");
}

#[test]
fn unread_pill_text_empty_when_nothing_is_new() {
    assert_eq!(unread_pill_text(0), "");
}

#[test]
fn unread_pill_text_stays_single_line() {
    let pill = unread_pill_text(7);
    assert!(!pill.contains('\n'));
    assert_eq!(pill.chars().filter(|c| *c == '·').count(), 1);
}
