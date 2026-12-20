//! Viewport-only transcript virtualization: equivalence + 120 FPS perf budget.
//!
//! These tests drive [`porcupine_tui::virtualize::VirtualTranscript`] through
//! the public `TuiApp` API only, and pin it against the reference flattening
//! implementation [`porcupine_tui::draw::transcript_lines`] row-for-row
//! (text, style, spans) across widths, scroll offsets, viewport heights,
//! themes, expansion toggles, streaming mutations and transcript clears.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use porcupine_core::{
    AgentEvent, ContentBlock, HudMode, InteractionMode, Message, Role, StreamEvent, ThinkingLevel,
};
use porcupine_tui::draw::{self, LineRef};
use porcupine_tui::theme;
use porcupine_tui::virtualize::{ViewportSlice, VirtualTranscript};
use porcupine_tui::{TuiApp, TuiOptions};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Instant;

const W_FRAME: usize = 120;
const H_FRAME: usize = 28;
/// Body origin of the chat pane in the 120x30 cockpit layout (top HUD rail +
/// separator above, pinned footer below).
const PANE_X: u16 = 1;
const PANE_Y: u16 = 2;

fn options() -> TuiOptions {
    TuiOptions {
        cwd: std::path::PathBuf::from("/home/dev/porcupine"),
        git_branch: Some("main".to_string()),
        model_label: "claude-fable-5".to_string(),
        thinking_level: ThinkingLevel::Medium,
        mode: InteractionMode::Auto,
        hud_mode: HudMode::Cockpit,
        version: "0.1.0".to_string(),
        startup_summary: "3 providers · 42 models · session s-1 · no plan".to_string(),
    }
}

/// The active palette is process-global, so tests that span more than one
/// frame-slice comparison serialize on this lock and pin the default theme.
/// (Separate integration binaries run as separate processes; this only guards
/// the tests inside `perf_virtual`.)
fn theme_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    let guard = LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    assert!(theme::set_theme("ember-neon"), "default theme available");
    guard
}

fn enter() -> KeyEvent {
    KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
}

/// The reference slice, computed straight from `draw::transcript_lines`: this
/// is exactly what `draw_transcript` blits with `app.scroll` clamped.
fn reference_slice(app: &TuiApp, width: usize, scroll: usize, height: usize) -> ViewportSlice {
    let full = draw::transcript_lines(app, width);
    let total = full.len();
    let max_scroll = total.saturating_sub(height);
    let clamped = scroll.min(max_scroll);
    let start = max_scroll.saturating_sub(clamped);
    let end = (start + height).min(total);
    ViewportSlice {
        total_lines: total,
        start_line: start,
        lines: full[start..end].to_vec(),
    }
}

fn assert_slice_eq(got: &ViewportSlice, want: &ViewportSlice, label: &str) {
    assert_eq!(got.total_lines, want.total_lines, "{label}: total_lines");
    assert_eq!(got.start_line, want.start_line, "{label}: start_line");
    assert_eq!(got.lines.len(), want.lines.len(), "{label}: line count");
    for (i, (g, w)) in got.lines.iter().zip(want.lines.iter()).enumerate() {
        assert_eq!(g.text, w.text, "{label}: row {i} text");
        assert_eq!(g.style, w.style, "{label}: row {i} style");
        assert_eq!(g.spans, w.spans, "{label}: row {i} spans");
    }
}

/// Compare `vt` against the reference at every interesting scroll offset for
/// one `(app, width, height)` combination.
fn assert_equivalent(
    vt: &mut VirtualTranscript,
    app: &TuiApp,
    width: usize,
    height: usize,
    label: &str,
) {
    let total = draw::transcript_lines(app, width).len();
    let max_scroll = total.saturating_sub(height);
    let mut offsets = vec![0usize, 1, 5];
    offsets.push(max_scroll.saturating_sub(1));
    offsets.push(max_scroll);
    offsets.push(max_scroll + 10);
    for scroll in offsets {
        let got = vt.visible_slice(app, width, scroll, height);
        let want = reference_slice(app, width, scroll, height);
        assert_slice_eq(
            &got,
            &want,
            &format!("{label} w={width} h={height} scroll={scroll}"),
        );
    }
}

// ---------------------------------------------------------------------------
// Fixtures
// ---------------------------------------------------------------------------

const FENCED_MD: &str =
    "# Cache layout\n\nA **markdown** paragraph with `inline code` and a list:\n\n\
- first item\n- second item with a longer tail so it wraps somewhere\n\n\
```rust\nfn visible(start: usize, height: usize) -> usize {\n    start + height\n}\n```\n\n\
Trailing prose after the fence.";

const DIFF: &str = "--- a/crates/porcupine-tui/src/draw.rs\n+++ b/crates/porcupine-tui/src/draw.rs\n\
@@ -1,4 +1,5 @@\n fn transcript_lines(app: &TuiApp, width: usize) -> Vec<LineRef> {\n-    flatten(app, width)\n+    // cached\n+    flatten(app, width)\n }";

/// A transcript touching every block style: user, assistant (markdown + fenced
/// code), thinking, diff tool card, regular tool, tool error, notice, info,
/// error and an inline image.
fn mixed_app() -> TuiApp {
    let mut app = TuiApp::new(options());
    app.handle_agent_event(AgentEvent::TurnStarted {
        turn_id: "turn-1".to_string(),
        session_id: "session-1".to_string(),
    });
    app.handle_agent_event(AgentEvent::Message {
        message: Message::user("explain the viewport cache and show a diff"),
    });
    app.handle_agent_event(AgentEvent::Message {
        message: Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "first line of reasoning\nsecond line\nthird line".to_string(),
                signature: None,
                redacted: None,
            },
            ContentBlock::Text {
                text: FENCED_MD.to_string(),
            },
        ]),
    });
    app.push_diff(DIFF);
    app.handle_agent_event(AgentEvent::ToolFinished {
        call_id: "call-1".to_string(),
        name: "bash".to_string(),
        is_error: false,
        output_preview: "cargo test\nrunning 42 tests\nall ok".to_string(),
        duration_ms: 1200,
    });
    app.handle_agent_event(AgentEvent::ToolFinished {
        call_id: "call-2".to_string(),
        name: "edit".to_string(),
        is_error: true,
        output_preview: "permission denied".to_string(),
        duration_ms: 8,
    });
    app.push_notice("a muted notice row\nand its second line");
    app.handle_agent_event(AgentEvent::Info {
        message: "info row from the host".to_string(),
    });
    app.handle_agent_event(AgentEvent::Error {
        message: "boom: simulated failure".to_string(),
        fatal: false,
    });
    app.push_image("image/png", "");
    app
}

// ---------------------------------------------------------------------------
// Equivalence across widths / scrolls / heights
// ---------------------------------------------------------------------------

#[test]
fn viewport_slice_matches_transcript_lines_reference() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let app = mixed_app();
    let mut vt = VirtualTranscript::new();
    for width in [40usize, 80, 120, 200] {
        for height in [1usize, 5, 24, 30] {
            assert_equivalent(&mut vt, &app, width, height, "mixed");
        }
        let total = draw::transcript_lines(&app, width).len();
        // viewport taller than the whole transcript
        assert_equivalent(&mut vt, &app, width, total + 5, "tall viewport");
        // zero-height viewport: no rows, sane start_line
        let got = vt.visible_slice(&app, width, 7, 0);
        let want = reference_slice(&app, width, 7, 0);
        assert_slice_eq(&got, &want, "zero height");
        assert!(got.lines.is_empty());
        // A zero-height viewport still yields an empty slice with a sane
        // `start_line` inside the transcript (byte-for-byte what the reference
        // produces, including the scroll clamp).
        assert!(got.start_line <= total, "start_line inside the transcript");
    }
    assert_eq!(theme::current().name, "ember-neon");
}

#[test]
fn empty_transcript_slice_is_empty() {
    theme::set_theme("ember-neon");
    let app = TuiApp::new(options());
    let mut vt = VirtualTranscript::new();
    for width in [40usize, 120] {
        let got = vt.visible_slice(&app, width, 0, 24);
        let want = reference_slice(&app, width, 0, 24);
        assert_slice_eq(&got, &want, "empty transcript");
        assert!(got.lines.is_empty());
    }
}

#[test]
fn help_tail_matches_reference_before_and_after_other_blocks() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let mut vt = VirtualTranscript::new();

    // Fresh app: `/help` is the only content.
    let mut fresh = TuiApp::new(options());
    fresh.set_input("/help");
    let _ = fresh.handle_key(enter());
    for width in [40usize, 80, 120, 200] {
        assert_equivalent(&mut vt, &fresh, width, 24, "fresh help");
    }

    // `/help` after a mixed transcript.
    let mut app = mixed_app();
    app.set_input("/help");
    let _ = app.handle_key(enter());
    for width in [40usize, 80, 120, 200] {
        assert_equivalent(&mut vt, &app, width, 30, "help after blocks");
    }
}

#[test]
fn theme_switch_and_expansion_toggles_invalidate_equivalently() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let mut app = mixed_app();
    let mut vt = VirtualTranscript::new();
    for name in ["synthwave", "light", "tokyo-night", "ember-neon"] {
        assert!(theme::set_theme(name), "theme {name} exists");
        for width in [40usize, 80, 120] {
            assert_equivalent(&mut vt, &app, width, 24, &format!("theme={name}"));
        }
    }
    app.set_thinking_expanded(true);
    for width in [40usize, 120] {
        assert_equivalent(&mut vt, &app, width, 24, "thinking expanded");
    }
    app.set_tools_expanded(true);
    for width in [40usize, 120] {
        assert_equivalent(&mut vt, &app, width, 24, "tools expanded");
    }
    app.set_tools_expanded(false);
    app.set_thinking_expanded(false);
    for width in [40usize, 120] {
        assert_equivalent(&mut vt, &app, width, 24, "collapsed again");
    }
    theme::set_theme("ember-neon");
}

#[test]
fn streaming_mutations_stay_equivalent_through_one_cache() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let mut app = TuiApp::new(options());
    let mut vt = VirtualTranscript::new();
    let check = |vt: &mut VirtualTranscript, app: &TuiApp, label: &str| {
        for width in [80usize, 120] {
            assert_equivalent(vt, app, width, 24, label);
        }
    };

    for i in 0..30 {
        app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
            delta: format!("chunk {i} of the streamed answer. "),
        }));
        check(&mut vt, &app, &format!("stream {i}"));
    }
    for i in 0..8 {
        app.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
            delta: format!("thinking delta {i}\n"),
        }));
        check(&mut vt, &app, &format!("thinking {i}"));
    }
    app.push_notice("notice after streaming\nwith a second line");
    check(&mut vt, &app, "notice");
    app.push_diff(DIFF);
    check(&mut vt, &app, "diff");
    app.handle_agent_event(AgentEvent::Message {
        message: Message::new(Role::User, vec![ContentBlock::text("next prompt")]),
    });
    check(&mut vt, &app, "user message");
    app.handle_agent_event(AgentEvent::Error {
        message: "tool blew up".to_string(),
        fatal: false,
    });
    check(&mut vt, &app, "error");
    app.push_image("image/png", "");
    check(&mut vt, &app, "image");

    // Clear via the public API, then rebuild.
    app.clear_transcript();
    check(&mut vt, &app, "cleared");
    app.push_notice("post-clear notice");
    app.handle_agent_event(AgentEvent::Message {
        message: Message::assistant(vec![ContentBlock::text("post clear markdown **blob**")]),
    });
    check(&mut vt, &app, "post-clear rebuild");

    // `/clear` through the composer path.
    app.set_input("/clear");
    let _ = app.handle_key(enter());
    check(&mut vt, &app, "slash clear");
}

#[test]
fn cache_is_incremental_in_the_steady_state() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let mut app = TuiApp::new(options());
    for i in 0..40 {
        app.handle_agent_event(AgentEvent::Message {
            message: Message::assistant(vec![ContentBlock::text(format!(
                "block {i} with **markdown**\n\n- a\n- b\n\n```rust\nfn f{i}() {{}}\n```"
            ))]),
        });
        app.push_notice(&format!("notice {i}"));
    }
    let mut vt = VirtualTranscript::new();
    let _ = vt.visible_slice(&app, W_FRAME, 0, H_FRAME);
    let cold = vt.stats();
    assert_eq!(
        cold.rendered_blocks,
        app.transcript_len(),
        "cold frame renders every block"
    );

    let _ = vt.visible_slice(&app, W_FRAME, 0, H_FRAME);
    let warm = vt.stats();
    assert_eq!(warm.rendered_blocks, 0, "warm frame must not re-render");
    assert_eq!(warm.cached_blocks, app.transcript_len());

    // Scrolling is render-free.
    let _ = vt.visible_slice(&app, W_FRAME, 11, H_FRAME);
    assert_eq!(
        vt.stats().rendered_blocks,
        0,
        "scrolling must not re-render"
    );

    // One append re-renders exactly one block.
    app.push_notice("one new row");
    let _ = vt.visible_slice(&app, W_FRAME, 11, H_FRAME);
    assert_eq!(vt.stats().rendered_blocks, 1, "only the new block renders");

    // A busy ancestor-less steady state: only live blocks re-render.
    app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
        delta: "live text".to_string(),
    }));
    for _ in 0..5 {
        let _ = vt.visible_slice(&app, W_FRAME, 0, H_FRAME);
    }
    assert_eq!(vt.stats().rendered_blocks, 1, "one live block re-renders");

    // total_lines / max_scroll agree with the slice.
    let total = vt.total_lines(&app, W_FRAME);
    let slice = vt.visible_slice(&app, W_FRAME, 0, H_FRAME);
    assert_eq!(slice.total_lines, total);
    assert_eq!(
        vt.max_scroll(&app, W_FRAME, H_FRAME),
        total.saturating_sub(H_FRAME)
    );
}

// ---------------------------------------------------------------------------
// 120 FPS performance budget
// ---------------------------------------------------------------------------

/// Build a 1,000-block transcript mixing the three dominant block shapes:
/// 340 assistant markdown blocks (each with a paragraph, a list and a fenced
/// rust code block), 330 diff tool cards (`push_diff`, rendered expanded with
/// colored hunks) and 330 thinking/notice rows (a finalized thinking block plus
/// a muted notice per iteration). That averages ~10 rendered rows per block
/// and keeps the markdown/diff renderers — the expensive ones — well
/// represented.
fn thousand_block_transcript() -> TuiApp {
    let mut app = TuiApp::new(options());
    for i in 0..330 {
        app.handle_agent_event(AgentEvent::Message {
            message: Message::assistant(vec![ContentBlock::Thinking {
                thinking: format!("step {i}: inspecting the render path\nand the cache keys"),
                signature: None,
                redacted: None,
            }]),
        });
        app.push_diff(&format!(
            "--- a/src/block_{i}.rs\n+++ b/src/block_{i}.rs\n@@ -1,5 +1,6 @@\n \
             fn render_{i}(width: usize) -> Vec<LineRef> {{\n\
             -    flatten(app, width)\n\
             +    cache.visible(width)\n\
             +    // cached row {i}\n\
              }}\n"
        ));
    }
    for i in 0..340 {
        app.handle_agent_event(AgentEvent::Message {
            message: Message::assistant(vec![ContentBlock::text(format!(
                "## Step {i}\n\nParagraph {i} with **emphasis**, `inline code` and a sentence long \
                 enough to wrap in a 120-column pane.\n\n- bullet a\n- bullet b\n\n\
                 ```rust\nfn block_{i}(width: usize) -> usize {{\n    width.max(8)\n}}\n```"
            ))]),
        });
    }
    app
}

/// Blit only the visible rows into a ratatui frame buffer: one
/// `set_stringn`/style write per styled segment, exactly like
/// `draw::draw_transcript` does (minus the inline-image special case).
fn blit_lines(frame: &mut ratatui::Frame<'_>, lines: &[LineRef]) {
    let buf = frame.buffer_mut();
    let (w, h) = (buf.area.width, buf.area.height);
    let right = PANE_X + w.saturating_sub(PANE_X + 1);
    for (y, line) in (PANE_Y..h).zip(lines.iter()) {
        let mut x = PANE_X;
        for (text, style) in line.segments() {
            if x >= right {
                break;
            }
            let avail = (right - x) as usize;
            let (t, wd) = porcupine_tui::textwrap::truncate_hard(&text, avail);
            if wd == 0 {
                break;
            }
            let _ = buf.set_stringn(x, y, &t, wd, style);
            x += wd as u16;
        }
    }
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = samples.len();
    if n == 0 {
        return 0.0;
    }
    if n % 2 == 1 {
        samples[n / 2]
    } else {
        (samples[n / 2 - 1] + samples[n / 2]) / 2.0
    }
}

#[test]
fn warm_frame_budget_is_under_two_milliseconds_for_1000_blocks() {
    let _theme = theme_lock();
    theme::set_theme("ember-neon");
    let app = thousand_block_transcript();
    assert!(
        app.transcript_len() >= 990,
        "expected a ~1000 block transcript, got {}",
        app.transcript_len()
    );

    let mut vt = VirtualTranscript::new();
    let mut terminal =
        Terminal::new(TestBackend::new(W_FRAME as u16, H_FRAME as u16 + 2)).expect("test backend");

    // --- cold frame: cache build -------------------------------------------
    let cold_start = Instant::now();
    let cold_slice = vt.visible_slice(&app, W_FRAME, 0, H_FRAME).lines;
    terminal
        .draw(|f| blit_lines(f, &cold_slice))
        .expect("cold draw");
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1e3;
    let cold_stats = vt.stats();
    assert_eq!(
        cold_stats.rendered_blocks,
        app.transcript_len(),
        "cold frame renders every block once"
    );

    // --- warm-up frames -----------------------------------------------------
    for _ in 0..5 {
        let slice = vt.visible_slice(&app, W_FRAME, 0, H_FRAME).lines;
        terminal
            .draw(|f| blit_lines(f, &slice))
            .expect("warmup draw");
    }
    assert_eq!(
        vt.stats().rendered_blocks,
        0,
        "warm-up frames must hit the memo table"
    );

    // --- measure 60 frames --------------------------------------------------
    let frames = 60usize;
    let mut samples_us = Vec::with_capacity(frames);
    for frame in 0..frames {
        // Scroll every frame so the measured path is slice + blit, not a
        // repeated identical call that could be hoisted.
        let scroll = (frame * 3) % 90;
        let start = Instant::now();
        let slice = vt.visible_slice(&app, W_FRAME, scroll, H_FRAME);
        let total = slice.total_lines;
        let start_line = slice.start_line;
        let lines = slice.lines;
        terminal
            .draw(|f| blit_lines(f, &lines))
            .expect("frame draw");
        let elapsed_us = start.elapsed().as_secs_f64() * 1e6;
        assert_eq!(lines.len(), H_FRAME, "frame {frame} blit row count");
        assert!(total >= H_FRAME);
        assert!(start_line <= total.saturating_sub(H_FRAME));
        samples_us.push(elapsed_us);
    }
    assert_eq!(vt.stats().rendered_blocks, 0, "measured frames stay warm");

    let total_lines = vt.total_lines(&app, W_FRAME);
    let med_us = median(&mut samples_us);
    let med_ms = med_us / 1_000.0;
    let worst_ms = samples_us.iter().copied().fold(0.0f64, f64::max) / 1_000.0;
    let mean_ms = samples_us.iter().sum::<f64>() / samples_us.len() as f64 / 1_000.0;

    // Split the steady-state frame into its two halves so the budget report
    // shows where the time goes (informational only, no asserts).
    let mut slice_only_us = Vec::with_capacity(frames);
    for frame in 0..frames {
        let scroll = (frame * 3) % 90;
        let start = Instant::now();
        let slice = vt.visible_slice(&app, W_FRAME, scroll, H_FRAME);
        slice_only_us.push(start.elapsed().as_secs_f64() * 1e6);
        std::hint::black_box(&slice);
    }
    let mut blit_only_us = Vec::with_capacity(frames);
    let lines_for_blit = vt.visible_slice(&app, W_FRAME, 0, H_FRAME).lines;
    for _ in 0..frames {
        let start = Instant::now();
        terminal
            .draw(|f| blit_lines(f, &lines_for_blit))
            .expect("blit-only draw");
        blit_only_us.push(start.elapsed().as_secs_f64() * 1e6);
    }
    let slice_med_ms = median(&mut slice_only_us) / 1_000.0;
    let blit_med_ms = median(&mut blit_only_us) / 1_000.0;
    eprintln!(
        "[perf_virtual] split: slice_median={slice_med_ms:.3}ms blit_median={blit_med_ms:.3}ms"
    );

    // Reference cost of the naive path for contrast (informational only).
    let naive_start = Instant::now();
    let naive = draw::transcript_lines(&app, W_FRAME);
    let naive_ms = naive_start.elapsed().as_secs_f64() * 1e3;
    assert_eq!(naive.len(), total_lines);

    eprintln!(
        "[perf_virtual] blocks={} total_lines={} frame={}x{} \
         cold_build={:.3}ms warm_median={:.3}ms warm_mean={:.3}ms warm_max={:.3}ms \
         naive_full_flatten={:.3}ms speedup={:.1}x",
        app.transcript_len(),
        total_lines,
        W_FRAME,
        H_FRAME,
        cold_ms,
        med_ms,
        mean_ms,
        worst_ms,
        naive_ms,
        if med_ms > 0.0 { naive_ms / med_ms } else { 0.0 }
    );

    let budget_ms = if cfg!(debug_assertions) { 10.0 } else { 2.0 };
    assert!(
        med_ms < budget_ms,
        "warm median frame time {med_ms:.3} ms exceeds the {budget_ms:.1} ms budget"
    );
    // Soft, informational cold bound: cache build for 1000 live-free blocks.
    assert!(
        cold_ms < 2_000.0,
        "cold cache build {cold_ms:.3} ms is unreasonably slow"
    );
}
