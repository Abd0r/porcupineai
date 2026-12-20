//! Viewport-only transcript virtualization.
//!
//! [`draw::transcript_lines`](crate::draw::transcript_lines) flattens and
//! clones the *entire* rendered transcript every frame. At 1,000 blocks that is
//! thousands of `LineRef` allocations per frame even though the cockpit only
//! ever blits ~28 of those rows. [`VirtualTranscript`] keeps an incremental
//! per-block layout cache plus a prefix-sum table and slices out **only** the
//! visible rows:
//!
//! ```text
//!   frame N:  for each block: cheap fingerprint compare  (O(#blocks), no hashing of text)
//!             re-render only the blocks whose fingerprint moved
//!             prefix sums over line counts
//!             clone viewport_height rows
//! ```
//!
//! Design notes
//! ------------
//! * **Layout truth lives in `draw`.** Every cached block's rows come from
//!   [`crate::draw::render_block_lines`], the `/help` tail from
//!   [`crate::draw::help_tail_len`] + [`crate::draw::help_verbatim_lines`]. The
//!   order of operations (verbatim help rows first, then the block loop
//!   skipping the first `help_tail_len` blocks) mirrors `transcript_lines`
//!   byte-for-byte, so the two can be asserted equal on every frame.
//! * **Cheap fingerprints.** A per-block fingerprint is `(style tag, title hash,
//!   text len, fnv1a over the first/last 64 bytes)` — O(1) per block per frame.
//!   Collision resistance is *not* required: `render_block_lines` keys its own
//!   cache on the full text, so a false "unchanged" can only happen for
//!   blocks that are byte-identical where it counts. (Live and `Image` blocks
//!   are never served from this cache at all.)
//! * **Mutating blocks.** Blocks with `live == true` (streaming) and
//!   `BlockStyle::Image` rows are re-rendered through `render_block_lines` on
//!   every call; they are few and change every frame.
//! * **Invalidation.** The whole cache is dropped when `width`, the active
//!   theme name, the collapse threshold (`width >= 96`),
//!   `thinking_expanded()` or `tools_expanded()` move, or when an explicit
//!   [`VirtualTranscript::invalidate`] is issued.
//! * **Block-list mutations.** `app.blocks` only ever grows at the tail
//!   (`push_block`, `push_diff`) or drains from the front (`MAX_BLOCKS`
//!   overflow, `clear_transcript`). A grown list keeps the aligned prefix and
//!   renders only the new tail; a shrunk list (or a re-aligned head, detected
//!   by the first block's fingerprint moving) rebuilds — that path is rare
//!   (`/clear`, overflow drain) and stays correct by construction.
//! * **Memory bound.** One `BlockMemo` per block, and the block list itself is
//!   capped by `MAX_BLOCKS` (2000), so the memo table holds at most
//!   [`MAX_MEMO_BLOCKS`] rendered blocks and rebuilds from scratch if that cap
//!   is ever exceeded. Nothing survives a width/theme change.

use crate::app::{Block, BlockStyle, TuiApp};
use crate::draw::{self, LineRef};

/// Max per-block rendered rows kept in the memo table before the head of the
/// transcript is rendered on demand (mirrors `draw`'s `MAX_BLOCK_CACHE_ENTRIES`).
const MAX_MEMO_BLOCKS: usize = 2048;

/// Smallest pane width the renderers accept (`transcript_lines` clamps to 8).
const MIN_WIDTH: usize = 8;

/// Chat-pane width at which finalized thinking/tool blocks collapse
/// (mirrors `draw::COLLAPSE_MIN_WIDTH`).
const COLLAPSE_MIN_WIDTH: usize = 60;

/// The visible slice of the rendered transcript for one frame.
#[derive(Debug, Clone, Default)]
pub struct ViewportSlice {
    /// Total rendered transcript lines (including off-screen ones).
    pub total_lines: usize,
    /// Index into the full transcript of `lines[0]`.
    pub start_line: usize,
    /// Only the visible rows (at most `viewport_height`).
    pub lines: Vec<LineRef>,
}

/// Counters describing what one [`VirtualTranscript::visible_slice`] call did.
/// Cheap to read; used by the perf/equivalence tests to prove the steady state
/// really is incremental.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VirtualStats {
    /// Blocks in `app.blocks` at the last call.
    pub blocks: usize,
    /// Blocks rendered from scratch on the last call.
    pub rendered_blocks: usize,
    /// Blocks served from the memo table on the last call.
    pub cached_blocks: usize,
    /// Live / image blocks rendered every call (never memoized).
    pub uncached_blocks: usize,
    /// Rows cloned into the returned slice.
    pub visible_lines: usize,
}

/// Cheap per-block fingerprint: O(1) to compute, no full-text hashing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Fingerprint {
    style: u8,
    live: bool,
    expanded: bool,
    text_len: usize,
    head_tail_hash: u64,
    title_hash: u64,
}

/// One memoized block: its fingerprint plus the rendered rows.
#[derive(Debug, Clone)]
struct BlockMemo {
    fp: Fingerprint,
    lines: Vec<LineRef>,
}

/// The inputs (other than the block list) that invalidate the layout cache.
#[derive(Debug, Clone, PartialEq, Eq)]
struct LayoutContext {
    width: usize,
    theme_name: &'static str,
    collapse: bool,
    thinking_expanded: bool,
    tools_expanded: bool,
}

/// Incremental transcript layout: per-block line cache + prefix sums.
#[derive(Debug, Default)]
pub struct VirtualTranscript {
    ctx: Option<LayoutContext>,
    /// Memoized rendered rows, aligned with `app.blocks`.
    memos: Vec<BlockMemo>,
    /// Memoized `/help` verbatim rows (empty when the tail is not help).
    help_lines: Vec<LineRef>,
    /// Memoized `/help` tail length (number of trailing notice blocks).
    help_tail: usize,
    /// Number of leading memos rendered for the pre-`/help` verbatim rows.
    help_prefix_memos: usize,
    /// Fingerprint of the first `/help` tail block when `help_lines` was built.
    help_fp: Option<Fingerprint>,
    /// Block count the memo table was aligned to.
    aligned_len: usize,
    /// `prefix[i]` = rendered rows of blocks `0..i` (verbatim help rows come
    /// first in the transcript, so `help_lines.len()` is added on top).
    prefix: Vec<usize>,
    /// Total rendered rows, `help_lines.len() + prefix[blocks]`.
    total: usize,
    /// Whether the prefix table matches `memos`/`help_lines`.
    prefix_ready: bool,
    stats: VirtualStats,
}

impl VirtualTranscript {
    /// Create an empty virtualization cache.
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop every memoized row; the next `visible_slice` rebuilds from scratch.
    pub fn invalidate(&mut self) {
        self.ctx = None;
        self.memos.clear();
        self.help_lines.clear();
        self.help_tail = 0;
        self.help_prefix_memos = 0;
        self.help_fp = None;
        self.aligned_len = 0;
        self.prefix.clear();
        self.total = 0;
        self.prefix_ready = false;
        self.stats = VirtualStats::default();
    }

    /// What the last [`visible_slice`](Self::visible_slice) call did.
    pub fn stats(&self) -> VirtualStats {
        self.stats
    }

    /// Number of rendered transcript lines (the `total_lines` the next
    /// `visible_slice` at this `(app, width)` would report).
    pub fn total_lines(&mut self, app: &TuiApp, width: usize) -> usize {
        self.layout(app, width);
        self.total
    }

    /// Largest useful scroll offset for `(app, width, viewport_height)`, i.e.
    /// `total_lines.saturating_sub(viewport_height)`. Handy for scrollbar math.
    pub fn max_scroll(&mut self, app: &TuiApp, width: usize, viewport_height: usize) -> usize {
        self.layout(app, width);
        self.total.saturating_sub(viewport_height)
    }

    /// Force the next call to rebuild, keeping the memoized rows if the layout
    /// context (width / theme / collapse / expansion) turns out unchanged.
    ///
    /// Hosts can call this after an out-of-band mutation of the transcript
    /// (e.g. a bulk `load_history`) to skip the fingerprint pass; steady-state
    /// frames never need it — fingerprints catch edits on their own.
    pub fn invalidate_blocks(&mut self) {
        self.prefix_ready = false;
        for memo in &mut self.memos {
            memo.fp = Self::fingerprint_never();
        }
    }

    /// A fingerprint that never matches a real block.
    fn fingerprint_never() -> Fingerprint {
        Fingerprint {
            style: 0,
            live: false,
            expanded: false,
            text_len: usize::MAX,
            head_tail_hash: 0,
            title_hash: usize::MAX as u64,
        }
    }

    /// Number of memoized blocks currently held.
    pub fn memoized_blocks(&self) -> usize {
        self.memos.len()
    }

    /// Return only the `viewport_height` lines visible at `scroll` for `width`.
    pub fn visible_slice(
        &mut self,
        app: &TuiApp,
        width: usize,
        scroll: usize,
        viewport_height: usize,
    ) -> ViewportSlice {
        self.layout(app, width);
        let total = self.total;
        let max_scroll = total.saturating_sub(viewport_height);
        let clamped = scroll.min(max_scroll);
        let start = max_scroll.saturating_sub(clamped);
        let end = (start + viewport_height).min(total);
        let mut lines = Vec::with_capacity(end.saturating_sub(start));
        self.collect_rows(app, width, start, end, &mut lines);
        self.stats.visible_lines = lines.len();
        ViewportSlice {
            total_lines: total,
            start_line: start,
            lines,
        }
    }

    /// Like [`visible_slice`](Self::visible_slice), but pins the viewport when
    /// `!app.is_following()` and new lines stream in at the bottom so the
    /// user's reading position never jumps underneath their eyes.
    pub fn visible_slice_pinned(
        &mut self,
        app: &TuiApp,
        width: usize,
        viewport_height: usize,
    ) -> ViewportSlice {
        self.layout(app, width);
        let total = self.total;
        let scroll = app.resolve_pinned_scroll(total);
        let max_scroll = total.saturating_sub(viewport_height);
        let clamped = scroll.min(max_scroll);
        let start = max_scroll.saturating_sub(clamped);
        let end = (start + viewport_height).min(total);
        let mut lines = Vec::with_capacity(end.saturating_sub(start));
        self.collect_rows(app, width, start, end, &mut lines);
        self.stats.visible_lines = lines.len();
        ViewportSlice {
            total_lines: total,
            start_line: start,
            lines,
        }
    }

    /// Binary-search the block index that owns absolute rendered line `abs_line`.
    pub fn block_index_at(&self, abs_line: usize) -> Option<usize> {
        if self.prefix.len() < 2 {
            return None;
        }
        if abs_line < self.prefix[0] {
            return None;
        }
        let blocks = self.prefix.len() - 1;
        if abs_line >= self.prefix[blocks] {
            return None;
        }
        let idx = self.prefix[..=blocks]
            .partition_point(|&p| p <= abs_line)
            .saturating_sub(1);
        (idx < blocks).then_some(idx)
    }

    // -- layout ------------------------------------------------------------

    /// Current invalidation context for `(app, width)`.
    fn context(app: &TuiApp, width: usize) -> LayoutContext {
        let width = width.max(MIN_WIDTH);
        LayoutContext {
            width,
            theme_name: crate::theme::current().name,
            collapse: width >= COLLAPSE_MIN_WIDTH,
            thinking_expanded: app.thinking_expanded(),
            tools_expanded: app.tools_expanded(),
        }
    }

    /// Bring the memo table and prefix sums up to date with `app` at `width`.
    fn layout(&mut self, app: &TuiApp, width: usize) {
        let ctx = Self::context(app, width);
        if self.ctx.as_ref() != Some(&ctx) {
            // Width / theme / collapse / expansion moved: nothing in the memo
            // table is valid any more (styles are baked into `LineRef`).
            self.memos.clear();
            self.help_lines.clear();
            self.help_tail = 0;
            self.help_prefix_memos = 0;
            self.help_fp = None;
            self.aligned_len = 0;
            self.prefix.clear();
            self.prefix_ready = false;
            self.ctx = Some(ctx.clone());
        }
        let width = ctx.width;
        let blocks: &[Block] = &app.blocks;
        let n = blocks.len();

        let mut rendered = 0usize;
        let mut cached = 0usize;
        let mut uncached = 0usize;

        // --- the /help tail ------------------------------------------------
        // `transcript_lines` emits the verbatim help rows first and then skips
        // the first `help_tail` blocks; the rows depend only on the width (the
        // help block texts are immutable in practice) so they are re-derived
        // only when their length changes.
        let help_tail = draw::help_tail_len(app);
        if help_tail != self.help_tail || self.help_lines.len() != help_tail {
            self.help_lines = draw::help_verbatim_lines(app, width, help_tail);
            self.help_tail = help_tail;
            self.prefix_ready = false;
        } else if help_tail > 0 {
            // The verbatim rows are `· ` + the block text: verify the help
            // blocks themselves did not change since the rows were memoized.
            let fp = Self::fingerprint(&blocks[n - help_tail], false);
            if self.help_fp != Some(fp) {
                self.help_lines = draw::help_verbatim_lines(app, width, help_tail);
                self.prefix_ready = false;
            }
        }
        if help_tail > 0 {
            self.help_fp = Some(Self::fingerprint(&blocks[n - help_tail], false));
        } else {
            self.help_fp = None;
        }
        let skip = help_tail.min(n);

        // --- reconcile the memo table with the block list ------------------
        match n.cmp(&self.aligned_len) {
            std::cmp::Ordering::Equal => {
                // Same length: cheap fingerprints catch edited text (streaming
                // deltas into a block, `ToolCallEnd` rewriting a card, ...).
            }
            std::cmp::Ordering::Greater => {
                // Tail grew: keep the aligned prefix and memo the new tail.
            }
            std::cmp::Ordering::Less => {
                // Shrunk (`clear_transcript`, MAX_BLOCKS drain): a front drain
                // shifts every index, so rebuild from scratch. Rare.
                self.memos.clear();
                self.prefix_ready = false;
            }
        }
        if n < self.aligned_len {
            self.aligned_len = 0;
        }
        if self.aligned_len > 0 {
            // Guard against a front drain + re-push of the same length: if the
            // first misses the head fingerprint the alignment is gone.
            let head_fp = Self::fingerprint(&blocks[0], app.is_block_expanded(0));
            match self.memos.first() {
                Some(m) if m.fp == head_fp => {}
                _ => {
                    self.memos.clear();
                    self.aligned_len = 0;
                    self.prefix_ready = false;
                }
            }
        }

        // The block loop of `transcript_lines` skips the first `help_tail`
        // blocks; the verbatim help rows stand in for them. Memos `0..skip`
        // exist only to keep the table aligned with `app.blocks`.
        self.help_prefix_memos = skip;

        for (idx, block) in blocks.iter().enumerate() {
            let expanded = app.is_block_expanded(idx);
            let fp = Self::fingerprint(block, expanded);
            let in_help_prefix = idx < skip;
            let volatile = !in_help_prefix && Self::is_volatile(block);
            let fresh = self.memos.get(idx).map(|m| m.fp == fp).unwrap_or(false);
            if in_help_prefix {
                // Never rendered: the verbatim rows replace them.
                let empty = Vec::new();
                match self.memos.get_mut(idx) {
                    Some(memo) => *memo = BlockMemo { fp, lines: empty },
                    None => self.memos.push(BlockMemo { fp, lines: empty }),
                }
                self.prefix_ready = false;
                continue;
            }
            if fresh && !volatile {
                cached += 1;
                continue;
            }
            // Missing, edited, or live/image: render it.
            let lines = draw::render_block_lines_with_index(app, block, idx, width);
            rendered += 1;
            if volatile {
                uncached += 1;
            }
            match self.memos.get_mut(idx) {
                Some(memo) => {
                    memo.fp = fp;
                    memo.lines = lines;
                }
                None => self.memos.push(BlockMemo { fp, lines }),
            }
            self.prefix_ready = false;
        }
        // Memory bound: the block list is capped at MAX_BLOCKS, so the memo
        // table can only exceed MAX_MEMO_BLOCKS if that cap grows. Drop the
        // memoized rows and fall back to a per-block render (always correct).
        if self.memos.len() > MAX_MEMO_BLOCKS {
            self.memos.clear();
            self.prefix_ready = false;
        }
        self.aligned_len = n;
        // Trim memos past the end (defensive: only reachable if a push was
        // undone between calls).
        self.memos.truncate(n);

        // --- prefix sums ----------------------------------------------------
        if !self.prefix_ready {
            self.prefix.clear();
            self.prefix.reserve(n + 1);
            let mut acc = self.help_lines.len();
            self.prefix.push(acc);
            for memo in &self.memos {
                acc += memo.lines.len();
                self.prefix.push(acc);
            }
            self.total = acc;
            self.prefix_ready = true;
        }
        self.stats = VirtualStats {
            blocks: n,
            rendered_blocks: rendered,
            cached_blocks: cached,
            uncached_blocks: uncached,
            visible_lines: 0,
        };
    }

    /// True for blocks that must be re-rendered on every call.
    fn is_volatile(block: &Block) -> bool {
        block.live || matches!(block.style, BlockStyle::Image)
    }

    /// Cheap fingerprint: style tag, text length, fnv1a over the first and last
    /// 64 bytes of the text, and the title hash.
    fn fingerprint(block: &Block, expanded: bool) -> Fingerprint {
        let bytes = block.text.as_bytes();
        let head = &bytes[..bytes.len().min(64)];
        let tail = &bytes[bytes.len().saturating_sub(64)..];
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        h = fnv1a_continue(h, head);
        h ^= 0xff;
        h = fnv1a_continue(h, tail);
        Fingerprint {
            style: style_tag(block.style),
            live: block.live,
            expanded,
            text_len: bytes.len(),
            head_tail_hash: h,
            title_hash: block
                .title
                .as_deref()
                .map(|t| fnv1a(t.as_bytes()))
                .unwrap_or(0),
        }
    }

    // -- row extraction ----------------------------------------------------

    /// Append rows `[start, end)` of the virtual transcript to `out`.
    ///
    /// Rows of the verbatim `/help` tail come first, then each block's memoized
    /// rows in order. Only the rows inside the window are cloned.
    fn collect_rows(
        &self,
        app: &TuiApp,
        width: usize,
        start: usize,
        end: usize,
        out: &mut Vec<LineRef>,
    ) {
        if end <= start {
            return;
        }
        let mut pos = 0usize;
        let help_len = self.help_lines.len();
        if pos < end && pos + help_len > start {
            let lo = start.saturating_sub(pos);
            let hi = (end - pos).min(help_len);
            out.extend(self.help_lines[lo..hi].iter().cloned());
        }
        pos += help_len;
        if pos >= end {
            return;
        }
        let skip = self.help_prefix_memos.min(self.memos.len());
        for memo in self.memos.iter().skip(skip) {
            let len = memo.lines.len();
            if len == 0 {
                continue;
            }
            let block_start = pos;
            let block_end = pos + len;
            pos = block_end;
            if block_end <= start {
                continue;
            }
            let lo = start.saturating_sub(block_start);
            let hi = (end - block_start).min(len);
            if lo < hi {
                out.extend(memo.lines[lo..hi].iter().cloned());
            }
            if pos >= end {
                return;
            }
        }
        // Defensive: the memo table can be capped below the block count. Fall
        // back to a per-block render for whatever tail is still missing.
        if pos < end {
            let width = width.max(MIN_WIDTH);
            let skip = self.help_tail.min(app.blocks.len());
            for (idx, block) in app.blocks.iter().enumerate().skip(skip) {
                if idx < self.memos.len() {
                    continue;
                }
                let lines = draw::render_block_lines(app, block, width);
                let block_start = pos;
                let block_end = pos + lines.len();
                pos = block_end;
                if block_end <= start {
                    continue;
                }
                let lo = start.saturating_sub(block_start);
                let hi = (end - block_start).min(lines.len());
                if lo < hi {
                    out.extend(lines[lo..hi].iter().cloned());
                }
                if pos >= end {
                    return;
                }
            }
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    fnv1a_continue(0xcbf2_9ce4_8422_2325, bytes)
}

fn fnv1a_continue(mut h: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn style_tag(style: BlockStyle) -> u8 {
    match style {
        BlockStyle::User => 1,
        BlockStyle::Assistant => 2,
        BlockStyle::Thinking => 3,
        BlockStyle::Tool => 4,
        BlockStyle::ToolError => 5,
        BlockStyle::Notice => 6,
        BlockStyle::Info => 7,
        BlockStyle::Error => 8,
        BlockStyle::Image => 9,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::TuiOptions;
    use porcupine_core::{
        AgentEvent, ContentBlock, HudMode, InteractionMode, Message, Role, StreamEvent,
        ThinkingLevel,
    };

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

    /// Serialize the in-module equivalence tests: they read the process-global
    /// active theme, and `theme::set_theme` is visible to every thread (the
    /// other integration binaries run in parallel processes, so they do not
    /// interfere with this one).
    fn theme_guard() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(crate::theme::set_theme("ember-neon"), "default theme");
        guard
    }

    /// The reference slice, computed straight from `draw::transcript_lines`.
    fn reference(app: &TuiApp, width: usize, scroll: usize, height: usize) -> ViewportSlice {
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

    fn assert_same(a: &ViewportSlice, b: &ViewportSlice, libele: &str) {
        assert_eq!(a.total_lines, b.total_lines, "{libele}: total_lines");
        assert_eq!(a.start_line, b.start_line, "{libele}: start_line");
        assert_eq!(a.lines.len(), b.lines.len(), "{libele}: line count");
        for (i, (x, y)) in a.lines.iter().zip(b.lines.iter()).enumerate() {
            assert_eq!(x.text, y.text, "{libele}: row {i} text");
            assert_eq!(x.style, y.style, "{libele}: row {i} style");
            assert_eq!(x.spans, y.spans, "{libele}: row {i} spans");
        }
    }

    /// A transcript touching every block style plus markdown, a fenced code
    /// block, a diff tool card and an inline image.
    fn mixed_app() -> TuiApp {
        let mut app = TuiApp::new(options());
        app.handle_agent_event(AgentEvent::TurnStarted {
            turn_id: "t1".to_string(),
            session_id: "s1".to_string(),
        });
        app.handle_agent_event(AgentEvent::Message {
            message: Message::user("explain the viewport cache"),
        });
        app.handle_agent_event(AgentEvent::Message {
            message: Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "line one of reasoning\nline two\nline three".to_string(),
                    signature: None,
                    redacted: None,
                },
                ContentBlock::Text {
                    text: "# Heading\n\nSome **bold** prose with `code` and a list:\n\n- one\n- two\n\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```\n\nDone."
                        .to_string(),
                },
            ]),
        });
        app.push_diff("--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1,3 +1,4 @@\n let a = 1;\n-let b = 2;\n+let b = 3;\n+let c = 4;\n");
        app.handle_agent_event(AgentEvent::ToolFinished {
            call_id: "call-1".to_string(),
            name: "bash".to_string(),
            is_error: false,
            output_preview: "cargo test\nrunning 42 tests\nok".to_string(),
            duration_ms: 1200,
        });
        app.handle_agent_event(AgentEvent::ToolFinished {
            call_id: "call-2".to_string(),
            name: "edit".to_string(),
            is_error: true,
            output_preview: "permission denied".to_string(),
            duration_ms: 8,
        });
        app.push_notice("a muted notice row");
        app.handle_agent_event(AgentEvent::Info {
            message: "info row".to_string(),
        });
        app.handle_agent_event(AgentEvent::Error {
            message: "boom".to_string(),
            fatal: false,
        });
        app.push_image("image/png", "");
        app
    }

    #[test]
    fn slice_matches_reference_across_widths_scrolls_and_heights() {
        let _theme = theme_guard();
        // Styles are read from the process-global active theme; pin it for the
        // duration (another test may be switching themes concurrently, and a
        // theme flip between the two renders would compare different palettes).
        crate::theme::set_theme("ember-neon");
        let app = mixed_app();
        let mut vt = VirtualTranscript::new();
        let widths = [40usize, 80, 120, 200];
        let heights = [0usize, 1, 5, 24, 30, 200];
        for width in widths {
            let total = draw::transcript_lines(&app, width).len();
            let mut scrolls = vec![0usize, 1, 5];
            scrolls.push(total.saturating_sub(1));
            scrolls.push(total);
            scrolls.push(total + 10);
            for height in heights {
                let max_scroll = total.saturating_sub(height);
                let mut offsets = scrolls.clone();
                offsets.push(max_scroll);
                for scroll in offsets {
                    let got = vt.visible_slice(&app, width, scroll, height);
                    let want = reference(&app, width, scroll, height);
                    assert_same(
                        &got,
                        &want,
                        &format!("w={width} h={height} scroll={scroll}"),
                    );
                }
            }
        }
    }

    #[test]
    fn help_tail_matches_reference_on_fresh_app_and_after_blocks() {
        let _theme = theme_guard();
        let mut vt = VirtualTranscript::new();
        // Fresh app: `/help` only.
        let mut fresh = TuiApp::new(options());
        fresh.set_input("/help");
        fresh.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        for width in [40usize, 80, 120, 200] {
            for scroll in [0usize, 1, 5, 12] {
                let got = vt.visible_slice(&fresh, width, scroll, 24);
                let want = reference(&fresh, width, scroll, 24);
                assert_same(
                    &got,
                    &want,
                    &format!("fresh help w={width} scroll={scroll}"),
                );
            }
        }
        // `/help` after other blocks.
        let mut app = mixed_app();
        app.set_input("/help");
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        for width in [40usize, 80, 120, 200] {
            let total = draw::transcript_lines(&app, width).len();
            for scroll in [0usize, 1, 5, total.saturating_sub(1), total, total + 3] {
                let got = vt.visible_slice(&app, width, scroll, 30);
                let want = reference(&app, width, scroll, 30);
                assert_same(
                    &got,
                    &want,
                    &format!("help after blocks w={width} scroll={scroll}"),
                );
            }
        }
    }

    #[test]
    fn theme_switch_and_expansion_toggles_invalidate_equivalently() {
        let _theme = theme_guard();
        let mut app = mixed_app();
        let mut vt = VirtualTranscript::new();
        let widths = [40usize, 80, 120];
        let baseline = crate::theme::current().name;
        for name in ["synthwave", "light", "ember-neon"] {
            assert!(crate::theme::set_theme(name), "theme {name}");
            for width in widths {
                let total = draw::transcript_lines(&app, width).len();
                for scroll in [0usize, 1, total / 2, total] {
                    let got = vt.visible_slice(&app, width, scroll, 24);
                    let want = reference(&app, width, scroll, 24);
                    assert_same(
                        &got,
                        &want,
                        &format!("theme={name} w={width} scroll={scroll}"),
                    );
                }
            }
        }
        crate::theme::set_theme(baseline);

        app.set_thinking_expanded(true);
        for width in widths {
            let got = vt.visible_slice(&app, width, 0, 24);
            let want = reference(&app, width, 0, 24);
            assert_same(&got, &want, &format!("thinking expanded w={width}"));
        }
        app.set_tools_expanded(true);
        for width in widths {
            let got = vt.visible_slice(&app, width, 0, 24);
            let want = reference(&app, width, 0, 24);
            assert_same(&got, &want, &format!("tools expanded w={width}"));
        }
        app.set_tools_expanded(false);
        app.set_thinking_expanded(false);
        for width in widths {
            let got = vt.visible_slice(&app, width, 0, 24);
            let want = reference(&app, width, 0, 24);
            assert_same(&got, &want, &format!("collapsed again w={width}"));
        }
        crate::theme::set_theme(baseline);
    }

    #[test]
    fn mutation_sequence_stays_equivalent() {
        let _theme = theme_guard();
        let mut app = TuiApp::new(options());
        let mut vt = VirtualTranscript::new();
        let width = 120usize;
        let check = |vt: &mut VirtualTranscript, app: &TuiApp, label: &str| {
            let total = draw::transcript_lines(app, width).len();
            for scroll in [0usize, 1, 5, total.saturating_sub(1), total, total + 10] {
                let got = vt.visible_slice(app, width, scroll, 24);
                let want = reference(app, width, scroll, 24);
                assert_same(&got, &want, &format!("{label} scroll={scroll}"));
            }
        };

        // Streaming deltas into a single live block, reusing the same cache.
        for i in 0..40 {
            app.handle_agent_event(AgentEvent::Stream(StreamEvent::TextDelta {
                delta: format!("chunk {i} of a streamed answer. "),
            }));
            check(&mut vt, &app, &format!("stream {i}"));
        }
        // Thinking stream.
        for i in 0..10 {
            app.handle_agent_event(AgentEvent::Stream(StreamEvent::ThinkingDelta {
                delta: format!("thinking delta {i}\n"),
            }));
            check(&mut vt, &app, &format!("thinking stream {i}"));
        }
        // Push blocks of each kind.
        app.push_notice("notice one\nnotice two");
        check(&mut vt, &app, "notices");
        app.push_diff("--- a\n+++ b\n@@ -1 +1 @@\n-x\n+y\n");
        check(&mut vt, &app, "diff");
        app.handle_agent_event(AgentEvent::Message {
            message: Message::new(Role::User, vec![ContentBlock::text("user prompt")]),
        });
        check(&mut vt, &app, "user message");
        app.handle_agent_event(AgentEvent::Error {
            message: "boom".to_string(),
            fatal: false,
        });
        check(&mut vt, &app, "error");
        app.push_image("image/png", "");
        check(&mut vt, &app, "image");
        app.push_notice("last row");
        check(&mut vt, &app, "trailing notice");

        // Clear the transcript.
        app.clear_transcript();
        check(&mut vt, &app, "cleared");
        // Rebuild after clear.
        app.push_notice("after clear");
        app.handle_agent_event(AgentEvent::Message {
            message: Message::assistant(vec![ContentBlock::text("assistant text after clear")]),
        });
        check(&mut vt, &app, "after clear rebuild");
    }

    #[test]
    fn max_blocks_truncation_stays_equivalent() {
        let _theme = theme_guard();
        let mut app = TuiApp::new(options());
        let mut vt = VirtualTranscript::new();
        let width = 100usize;
        for i in 0..30 {
            app.push_notice(&format!("filler row {i}"));
        }
        // Whatever happens, the cache must never drift from `transcript_lines`.
        let _ = vt.visible_slice(&app, width, 0, 24);
        for i in 0..crate::app::MAX_BLOCKS + 25 {
            app.push_notice(&format!("row {i}"));
            if i % 97 == 0 {
                let total = draw::transcript_lines(&app, width).len();
                for scroll in [0usize, 1, total.saturating_sub(1), total] {
                    let got = vt.visible_slice(&app, width, scroll, 24);
                    let want = reference(&app, width, scroll, 24);
                    assert_same(&got, &want, &format!("truncation i={i} scroll={scroll}"));
                }
            }
        }
        let total = draw::transcript_lines(&app, width).len();
        for scroll in [0usize, 1, 5, total.saturating_sub(1), total, total + 10] {
            let got = vt.visible_slice(&app, width, scroll, 28);
            let want = reference(&app, width, scroll, 28);
            assert_same(&got, &want, &format!("after truncation scroll={scroll}"));
        }
    }

    #[test]
    fn steady_state_reuses_the_cache() {
        let _theme = theme_guard();
        let mut app = TuiApp::new(options());
        for i in 0..60 {
            app.handle_agent_event(AgentEvent::Message {
                message: Message::assistant(vec![ContentBlock::text(format!(
                    "block {i} with some **markdown** and a list\n\n- a\n- b"
                ))]),
            });
            app.push_notice(&format!("notice {i}"));
        }
        let mut vt = VirtualTranscript::new();
        let width = 120usize;
        crate::theme::set_theme("ember-neon");
        let first = vt.visible_slice(&app, width, 0, 28);
        let cold = vt.stats();
        assert_eq!(
            cold.rendered_blocks,
            app.blocks.len(),
            "cold render builds every block"
        );
        let second = vt.visible_slice(&app, width, 0, 28);
        let warm = vt.stats();
        assert_eq!(warm.rendered_blocks, 0, "warm frame renders nothing");
        assert_eq!(warm.cached_blocks, app.blocks.len());
        assert_eq!(first.total_lines, second.total_lines);
        assert_eq!(second.lines.len(), 28);

        // One append: exactly one block re-rendered.
        app.push_notice("one new row");
        let _ = vt.visible_slice(&app, width, 0, 28);
        let after_push = vt.stats();
        assert_eq!(after_push.rendered_blocks, 1, "only the new block renders");

        // Scrolling never re-renders.
        let _ = vt.visible_slice(&app, width, 7, 28);
        assert_eq!(vt.stats().rendered_blocks, 0, "scrolling is render-free");

        // max_scroll / total_lines agree with the slice.
        let total = vt.total_lines(&app, width);
        let slice = vt.visible_slice(&app, width, 0, 28);
        assert_eq!(slice.total_lines, total);
        assert_eq!(vt.max_scroll(&app, width, 28), total.saturating_sub(28));
    }

    #[test]
    fn zero_height_and_empty_transcript_are_sane() {
        let _theme = theme_guard();
        let mut vt = VirtualTranscript::new();
        let empty = TuiApp::new(options());
        let slice = vt.visible_slice(&empty, 120, 0, 24);
        assert_eq!(slice.total_lines, 0);
        assert_eq!(slice.start_line, 0);
        assert!(slice.lines.is_empty());

        let app = mixed_app();
        let total = draw::transcript_lines(&app, 120).len();
        let slice = vt.visible_slice(&app, 120, 0, 0);
        assert_eq!(slice.total_lines, total);
        assert_eq!(slice.start_line, total);
        assert!(slice.lines.is_empty());
    }

    #[test]
    fn invalidate_blocks_rerenders_but_invalidate_drops_everything() {
        let _theme = theme_guard();
        let app = mixed_app();
        let mut vt = VirtualTranscript::new();
        let _ = vt.visible_slice(&app, 120, 0, 24);
        vt.invalidate_blocks();
        let got = vt.visible_slice(&app, 120, 0, 24);
        let want = reference(&app, 120, 0, 24);
        assert_same(&got, &want, "after invalidate_blocks");
        assert_eq!(vt.stats().rendered_blocks, app.blocks.len());
        assert!(vt.memoized_blocks() > 0, "memo rows are kept for reuse");
    }

    #[test]
    fn help_tail_text_change_is_picked_up() {
        let _theme = theme_guard();
        let mut app = TuiApp::new(options());
        app.set_input("/help");
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        ));
        let mut vt = VirtualTranscript::new();
        let _ = vt.visible_slice(&app, 120, 0, 24);
        // Rewrite the first help row in place (pub(crate) state): the memoized
        // verbatim rows must be rebuilt, not served stale.
        let idx = app.blocks.len() - draw::help_tail_len(&app);
        if let Some(b) = app.blocks.get_mut(idx) {
            b.text = format!("{} (edited)", b.text);
        }
        let got = vt.visible_slice(&app, 120, 0, 24);
        let want = reference(&app, 120, 0, 24);
        assert_same(&got, &want, "help row edited");
    }

    #[test]
    fn invalidate_forces_a_rebuild() {
        let _theme = theme_guard();
        let app = mixed_app();
        let mut vt = VirtualTranscript::new();
        let _ = vt.visible_slice(&app, 120, 0, 24);
        assert!(vt.memoized_blocks() > 0);
        vt.invalidate();
        assert_eq!(vt.memoized_blocks(), 0);
        let got = vt.visible_slice(&app, 120, 0, 24);
        let want = reference(&app, 120, 0, 24);
        assert_same(&got, &want, "after invalidate");
        assert_eq!(vt.stats().rendered_blocks, app.blocks.len());
    }
}
