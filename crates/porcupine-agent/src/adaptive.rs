//! Adaptive reasoning selector.
//!
//! When `config.adaptive_thinking` is enabled the runtime picks a *concrete*
//! [`ThinkingLevel`] for each turn instead of sending the fixed, configured
//! level. The decision is a deterministic, offline heuristic: no extra model
//! call, no network, no randomness, so the same
//! `(prompt, tool_count, history_len)` triple always resolves to the same
//! level and tests can assert exact thresholds.
//!
//! The selector mirrors the heuristic pre-filter of the TypeScript
//! implementation (`packages/coding-agent/src/porcupine/adaptive-reasoning.ts`,
//! `heuristicAdaptiveEffort`) narrowed to the four levels this runtime emits:
//! `Off`, `Low`, `Medium` and `High`. `Minimal`, `XHigh` and `Max` are never
//! produced — `Off` covers "no thinking needed at all" and `High` is the
//! ceiling.
//!
//! # Scoring model
//!
//! 1. **Greeting gate.** An empty prompt resolves to [`ThinkingLevel::Off`].
//!    A prompt that is *only* a greeting / acknowledgement (optionally with
//!    punctuation, e.g. `hi`, `thanks!`, `good morning`) resolves to
//!    [`ThinkingLevel::Low`].
//! 2. **Weighted score.** Every signal adds a documented amount:
//!
//!    | Signal                                   | Weight |
//!    |------------------------------------------|--------|
//!    | prompt length > `LONG_PROMPT_CHARS`      | 2      |
//!    | prompt length > `VERY_LONG_PROMPT_CHARS` | +1     |
//!    | prompt length < `SHORT_PROMPT_CHARS`     | -1     |
//!    | ... but the prompt hit a complexity keyword (a terse *ask*) | -1 extra (the short-prompt discount is removed) |
//!    | fenced code block                        | 2      |
//!    | inline code (`backticks`)                | 1      |
//!    | multi-step / rigor keyword hit           | 1 each, capped at [`MAX_KEYWORD_WEIGHT`], plus [`COMPLEXITY_BONUS`] once any hit lands |
//!    | `tool_count >= MANY_TOOLS`               | 1      |
//!    | `tool_count >= VERY_MANY_TOOLS`          | +1     |
//!    | `history_len >= LONG_HISTORY`            | 1      |
//!    | `history_len >= VERY_LONG_HISTORY`       | +1     |
//!
//!    The score is clamped to `>= 0`.
//! 3. **Thresholds.** score `<= SCORE_LOW_MAX` (i.e. `0`) → `Low`, score
//!    `>= SCORE_HIGH_MIN` (3) → `High`, otherwise `Medium`. A prompt only
//!    stays `Low` when *nothing* pushes it up: it is short, carries no code
//!    or rigor keywords, the registry is small and the session is young.
//!
//! A short factual question ("what is the capital of France?") therefore lands
//! on `Low` (short prompt, no markers), a routine feature request on `Medium`,
//! and a long refactor / debugging brief — or any turn deep into a tool-heavy
//! session — on `High`.

use porcupine_core::ThinkingLevel;
use std::sync::atomic::{AtomicU8, Ordering};

/// Prompt at or above this many characters counts as "long" (+2).
pub const LONG_PROMPT_CHARS: usize = 400;
/// Prompt at or above this many characters takes an extra point (+1).
pub const VERY_LONG_PROMPT_CHARS: usize = 1200;
/// Prompt shorter than this many characters loses a point (-1).
pub const SHORT_PROMPT_CHARS: usize = 40;
/// Tool definitions in the registry at or above this count add a point.
pub const MANY_TOOLS: usize = 4;
/// Tool definitions at or above this count add a second point.
pub const VERY_MANY_TOOLS: usize = 8;
/// Transcript messages at or above this count add a point.
pub const LONG_HISTORY: usize = 20;
/// Transcript messages at or above this count add a second point.
pub const VERY_LONG_HISTORY: usize = 40;

/// Weight of the "long prompt" signal.
pub const LONG_PROMPT_WEIGHT: i32 = 2;
/// Weight of the "very long prompt" signal.
pub const VERY_LONG_PROMPT_WEIGHT: i32 = 1;
/// Weight of the "short prompt" signal (subtracted).
pub const SHORT_PROMPT_WEIGHT: i32 = -1;
/// Penalty applied when a prompt that *asks for work* (it hit at least one
/// complexity keyword) is shorter than `SHORT_PROMPT_CHARS`. One-word asks
/// like `"refactor the parser"` are terse, not trivial, so they do not get the
/// short-prompt discount. Stored as a positive magnitude, subtracted.
pub const SHORT_ASK_PENALTY: i32 = 1;
/// Weight of a fenced code block.
pub const FENCED_CODE_WEIGHT: i32 = 2;
/// Weight of inline code (backticks).
pub const INLINE_CODE_WEIGHT: i32 = 1;
/// Weight of one multi-step / rigor keyword hit.
pub const KEYWORD_WEIGHT: i32 = 1;
/// Cap on the total keyword contribution so keyword stuffing cannot alone
/// force `High`.
pub const MAX_KEYWORD_WEIGHT: i32 = 3;
/// Extra weight when `tool_count >= MANY_TOOLS`.
pub const MANY_TOOLS_WEIGHT: i32 = 1;
/// Extra weight when `tool_count >= VERY_MANY_TOOLS`.
pub const VERY_MANY_TOOLS_WEIGHT: i32 = 1;
/// Extra weight when `history_len >= LONG_HISTORY`.
pub const LONG_HISTORY_WEIGHT: i32 = 1;
/// Extra weight when `history_len >= VERY_LONG_HISTORY`.
pub const VERY_LONG_HISTORY_WEIGHT: i32 = 1;

/// Extra weight once at least one multi-step / rigor keyword hit. Means a
/// single explicit "refactor"/"debug"/"prove"/"step by step" is worth
/// `KEYWORD_WEIGHT + COMPLEXITY_BONUS` on its own.
pub const COMPLEXITY_BONUS: i32 = 1;

/// Highest score that still resolves to [`ThinkingLevel::Low`]: only a score
/// of exactly `0` (a short, unmarked, tool-light, early-session prompt) stays
/// `Low`.
pub const SCORE_LOW_MAX: i32 = 0;
/// Lowest score that resolves to [`ThinkingLevel::High`].
pub const SCORE_HIGH_MIN: i32 = 3;

/// Words that mark a multi-step, rigor-critical or analytically deep request.
/// Matched as whole words, case-insensitively.
const COMPLEXITY_KEYWORDS: &[&str] = &[
    "refactor",
    "parser",
    "architecture",
    "architect",
    "design",
    "debug",
    "investigate",
    "audit",
    "prove",
    "proof",
    "derive",
    "derivation",
    "analyze",
    "analyse",
    "analysis",
    "benchmark",
    "migrate",
    "migration",
    "review the",
    "code review",
    "review this",
    "review my",
    "implement",
    "explain why",
    "explain how",
    "optimize",
    "optimise",
    "perf",
    "security",
    "multi-file",
    "root cause",
    "race condition",
    "double-check",
    "verify",
    "carefully",
    "properly",
    "thorough",
    "algorithm",
    "complexity",
    "theorem",
    "integral",
    "step by step",
    "step-by-step",
    "think hard",
    "as hard as possible",
    "maximum depth",
];

/// Multi-word phrases that are worth more than a single keyword hit when the
/// prompt explicitly asks for extra reasoning depth.
const DEEP_PHRASES: &[&str] = &[
    "think hard",
    "as hard as possible",
    "maximum depth",
    "be thorough",
    "step by step",
    "step-by-step",
];

/// Multi-word greetings accepted as a whole phrase.
const GREETING_PHRASES: &[&str] = &[
    "good morning",
    "good night",
    "good evening",
    "good afternoon",
    "thank you",
    "thanks a lot",
];

/// Prompts that consist only of these words (plus punctuation) are treated as
/// pure greetings / acknowledgements.
const GREETING_WORDS: &[&str] = &[
    "hi", "hey", "hello", "yo", "sup", "hola", "howdy", "thanks", "thank", "thx", "ty", "ok",
    "okay", "k", "cool", "nice", "great", "bye", "cheers", "pls", "please",
];

/// Breakdown of a single adaptive decision. Returned by
/// [`score_adaptive_thinking`] so callers (and tests) can see *why* a turn
/// resolved the way it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveDecision {
    /// The resolved level (`Off`, `Low`, `Medium` or `High`).
    pub level: ThinkingLevel,
    /// The raw weighted score before thresholds were applied.
    pub score: i32,
    /// Number of keyword hits counted (pre-cap).
    pub keyword_hits: usize,
    /// True when the prompt was classified as a pure greeting.
    pub greeting: bool,
    /// True when the prompt contained a fenced code block.
    pub fenced_code: bool,
    /// Character count of the trimmed prompt.
    pub prompt_chars: usize,
}

/// The concrete levels adaptive mode may resolve to, lowest first.
pub const ADAPTIVE_LEVELS: [ThinkingLevel; 4] = [
    ThinkingLevel::Off,
    ThinkingLevel::Low,
    ThinkingLevel::Medium,
    ThinkingLevel::High,
];

/// Resolve the thinking level for one turn.
///
/// * `prompt` — the user prompt text for this turn.
/// * `tool_count` — number of tool definitions visible to the model.
/// * `history_len` — number of messages already in the transcript.
///
/// Deterministic: identical inputs always produce the same level.
pub fn resolve_adaptive_thinking(
    prompt: &str,
    tool_count: usize,
    history_len: usize,
) -> ThinkingLevel {
    score_adaptive_thinking(prompt, tool_count, history_len).level
}

/// Full scoring breakdown behind [`resolve_adaptive_thinking`].
pub fn score_adaptive_thinking(
    prompt: &str,
    tool_count: usize,
    history_len: usize,
) -> AdaptiveDecision {
    let trimmed = prompt.trim();
    let prompt_chars = trimmed.chars().count();

    if trimmed.is_empty() {
        return AdaptiveDecision {
            level: ThinkingLevel::Off,
            score: 0,
            keyword_hits: 0,
            greeting: false,
            fenced_code: false,
            prompt_chars: 0,
        };
    }

    let lower = trimmed.to_lowercase();
    let greeting = is_pure_greeting(&lower);
    if greeting {
        // Greetings get the cheapest *enabled* level: `Low` is the lowest
        // level the runtime emits for a real (non-empty) prompt, and it keeps
        // a channel open for the model without paying for deliberation.
        return AdaptiveDecision {
            level: ThinkingLevel::Low,
            score: 0,
            keyword_hits: 0,
            greeting: true,
            fenced_code: false,
            prompt_chars,
        };
    }

    let fenced_code = lower.matches("```").count() >= 2;
    let inline_code = !fenced_code && lower.contains('`');
    let keyword_hits = count_keyword_hits(&lower);

    let mut score: i32 = 0;

    // Length signals.
    if prompt_chars >= LONG_PROMPT_CHARS {
        score += LONG_PROMPT_WEIGHT;
    }
    if prompt_chars >= VERY_LONG_PROMPT_CHARS {
        score += VERY_LONG_PROMPT_WEIGHT;
    }
    // Short prompts are usually trivial lookups — unless they carry a
    // complexity keyword, in which case they are terse *asks* and the discount
    // is removed entirely.
    let short = prompt_chars < SHORT_PROMPT_CHARS;
    if short && keyword_hits == 0 {
        score += SHORT_PROMPT_WEIGHT;
    }
    if short && keyword_hits > 0 {
        score += SHORT_ASK_PENALTY;
    }

    // Code signals.
    if fenced_code {
        score += FENCED_CODE_WEIGHT;
    } else if inline_code {
        score += INLINE_CODE_WEIGHT;
    }

    // Multi-step / rigor keywords, capped.
    let keyword_weight = (keyword_hits as i32 * KEYWORD_WEIGHT).min(MAX_KEYWORD_WEIGHT);
    if keyword_hits > 0 {
        score += keyword_weight + COMPLEXITY_BONUS;
    }

    // Session shape signals.
    if tool_count >= MANY_TOOLS {
        score += MANY_TOOLS_WEIGHT;
    }
    if tool_count >= VERY_MANY_TOOLS {
        score += VERY_MANY_TOOLS_WEIGHT;
    }
    if history_len >= LONG_HISTORY {
        score += LONG_HISTORY_WEIGHT;
    }
    if history_len >= VERY_LONG_HISTORY {
        score += VERY_LONG_HISTORY_WEIGHT;
    }

    let score = score.max(0);
    let level = if score <= SCORE_LOW_MAX {
        ThinkingLevel::Low
    } else if score >= SCORE_HIGH_MIN {
        ThinkingLevel::High
    } else {
        ThinkingLevel::Medium
    };

    AdaptiveDecision {
        level,
        score,
        keyword_hits,
        greeting: false,
        fenced_code,
        prompt_chars,
    }
}

/// True when the whole (lowercased) prompt is greetings/acknowledgements and
/// punctuation only.
fn is_pure_greeting(lower: &str) -> bool {
    // Trim trailing punctuation and collapse whitespace so `good   morning!`
    // still matches the phrase list.
    let cleaned: String = lower
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '\'' || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if GREETING_PHRASES.contains(&collapsed.as_str()) {
        return true;
    }

    let mut words = 0usize;
    for raw in lower.split_whitespace() {
        let word = raw.trim_matches(|c: char| !c.is_alphanumeric() && c != '-');
        if word.is_empty() {
            continue;
        }
        words += 1;
        if !GREETING_WORDS.contains(&word) {
            return false;
        }
        // A greeting is a couple of words at most; anything longer is a
        // request, not small talk.
        if words > 2 {
            return false;
        }
    }
    words > 0
}

/// Count distinct complexity keyword / deep-phrase hits in `lower`.
fn count_keyword_hits(lower: &str) -> usize {
    let mut hits = 0usize;
    let mut seen: Vec<&str> = Vec::new();
    for phrase in DEEP_PHRASES.iter().chain(COMPLEXITY_KEYWORDS.iter()) {
        if seen.contains(phrase) {
            continue;
        }
        if contains_phrase(lower, phrase) {
            seen.push(phrase);
            hits += 1;
        }
    }
    hits
}

/// Whole-word-ish phrase containment. `needle` is expected to be lowercase.
///
/// Purely alphanumeric edges are word-boundary checked so `prove` does not
/// match `improve`; hyphenated phrases match literally.
fn contains_phrase(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let mut from = 0usize;
    while let Some(rel) = haystack[from..].find(needle) {
        let start = from + rel;
        let end = start + needle.len();
        let left_ok = match needle.chars().next() {
            Some(c) if c.is_alphanumeric() => match haystack[..start].chars().next_back() {
                Some(prev) => !prev.is_alphanumeric(),
                None => true,
            },
            _ => true,
        };
        let right_ok = match needle.chars().next_back() {
            Some(c) if c.is_alphanumeric() => match haystack[end..].chars().next() {
                Some(next) => !next.is_alphanumeric(),
                None => true,
            },
            _ => true,
        };
        if left_ok && right_ok {
            return true;
        }
        // Advance one char past the start to avoid an infinite loop.
        from = start + haystack[start..].chars().next().map_or(1, |c| c.len_utf8());
        if from >= haystack.len() {
            break;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Runtime diagnostics
// ---------------------------------------------------------------------------

/// Process-wide "last resolved level" slot.
///
/// The adaptive decision happens inside the turn loop; tests and RPC
/// diagnostics that cannot see the provider request need a way to observe it.
/// The slot stores the level as its `ThinkingLevel::as_str()` ordinal, `0`
/// meaning "nothing resolved yet" (see [`last_effective_thinking`]).
static LAST_EFFECTIVE_THINKING: AtomicU8 = AtomicU8::new(0);

fn encode_level(level: ThinkingLevel) -> u8 {
    ADAPTIVE_LEVELS
        .iter()
        .position(|l| *l == level)
        .map(|i| (i + 1) as u8)
        .unwrap_or(0)
}

fn decode_level(byte: u8) -> Option<ThinkingLevel> {
    if byte == 0 {
        return None;
    }
    ADAPTIVE_LEVELS.get((byte - 1) as usize).copied()
}

/// Record the level resolved for the most recent turn. Called by the runtime
/// right before a request is sent; exposed so embedders (RPC/HTTP status
/// endpoints) can publish it too.
pub fn record_effective_thinking(level: ThinkingLevel) {
    LAST_EFFECTIVE_THINKING.store(encode_level(level), Ordering::Release);
}

/// The level the adaptive selector resolved for the most recent turn, or
/// `None` when adaptive resolution has never run in this process.
///
/// This is a process-wide diagnostic: with several runtimes in one process
/// the value is whichever turn ran last. The per-runtime
/// `AgentRuntime::last_effective_thinking` is the precise source of truth.
pub fn last_effective_thinking() -> Option<ThinkingLevel> {
    decode_level(LAST_EFFECTIVE_THINKING.load(Ordering::Acquire))
}

/// Forget the recorded level (test helper).
pub fn clear_effective_thinking() {
    LAST_EFFECTIVE_THINKING.store(0, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_prompt_is_off() {
        assert_eq!(resolve_adaptive_thinking("", 10, 5), ThinkingLevel::Off);
        assert_eq!(
            resolve_adaptive_thinking("   \n\t ", 10, 5),
            ThinkingLevel::Off
        );
    }

    #[test]
    fn pure_greetings_resolve_low() {
        for prompt in [
            "hi",
            "hey!",
            "Hello.",
            "thanks",
            "Thanks!",
            "ok",
            "okay...",
            "good morning",
            "bye!",
            "thx",
        ] {
            let decision = score_adaptive_thinking(prompt, 2, 0);
            assert!(decision.greeting, "expected greeting for {prompt:?}");
            assert_eq!(decision.level, ThinkingLevel::Low, "for {prompt:?}");
        }
    }

    #[test]
    fn greeting_with_a_request_is_not_a_greeting() {
        let decision = score_adaptive_thinking("hi, please refactor the parser module", 2, 0);
        assert!(!decision.greeting);
        assert_ne!(decision.level, ThinkingLevel::Off);
    }

    #[test]
    fn short_factual_lookup_is_low() {
        // 30 chars -> short prompt (-1), no code, no keywords -> clamped to 0.
        let decision = score_adaptive_thinking("what is the capital of France?", 2, 0);
        assert_eq!(decision.prompt_chars, 30);
        assert_eq!(decision.keyword_hits, 0, "{decision:?}");
        assert_eq!(decision.score, 0);
        assert_eq!(decision.level, ThinkingLevel::Low);
    }

    #[test]
    fn short_prompt_with_markers_is_not_low() {
        // Inline code (+1) + keyword (+1) + complexity bonus (+1) + terse ask
        // penalty (-1, the short-prompt discount is dropped for keyword asks).
        let decision = score_adaptive_thinking("debug `parse()` now", 2, 0);
        assert_eq!(decision.keyword_hits, 1);
        assert_eq!(
            decision.score,
            INLINE_CODE_WEIGHT + KEYWORD_WEIGHT + COMPLEXITY_BONUS + SHORT_ASK_PENALTY
        );
        assert_eq!(decision.level, ThinkingLevel::High);
    }

    #[test]
    fn normal_feature_request_is_medium() {
        // Plain implementation request: one keyword hit (implement + bonus),
        // no code, not short -> score 2 -> Medium.
        let prompt = "Implement a verbose flag for the CLI and document it in the README.";
        let decision = score_adaptive_thinking(prompt, 2, 2);
        assert_eq!(decision.keyword_hits, 1, "{decision:?}");
        assert_eq!(decision.score, KEYWORD_WEIGHT + COMPLEXITY_BONUS);
        assert_eq!(decision.level, ThinkingLevel::Medium, "{decision:?}");
    }

    #[test]
    fn plain_unmarked_request_is_low() {
        let prompt = "Add a flag to the CLI and document it in the readme.";
        let decision = score_adaptive_thinking(prompt, 2, 0);
        assert_eq!(decision.keyword_hits, 0);
        assert_eq!(decision.score, 0);
        assert_eq!(decision.level, ThinkingLevel::Low);
    }

    #[test]
    fn long_prompt_escalates() {
        let prompt = "x".repeat(LONG_PROMPT_CHARS + 10);
        let decision = score_adaptive_thinking(&prompt, 0, 0);
        // Long prompt (+2) alone is still only Medium.
        assert_eq!(decision.score, LONG_PROMPT_WEIGHT);
        assert_eq!(decision.level, ThinkingLevel::Medium);

        // One explicit rigor keyword on top pushes it to High.
        let with_keyword = format!("{prompt} please refactor it");
        let decision = score_adaptive_thinking(&with_keyword, 0, 0);
        assert_eq!(
            decision.score,
            LONG_PROMPT_WEIGHT + KEYWORD_WEIGHT + COMPLEXITY_BONUS
        );
        assert!(decision.score >= SCORE_HIGH_MIN, "{decision:?}");
        assert_eq!(decision.level, ThinkingLevel::High);
    }

    #[test]
    fn fenced_code_block_is_high() {
        let prompt = "Why does this fail?\n```rust\nfn main() { panic!() }\n```";
        let decision = score_adaptive_thinking(prompt, 2, 0);
        assert!(decision.fenced_code);
        // 2 (fence) + 1 (short prompt) -> 3, no keyword hit -> Medium.
        assert_eq!(decision.keyword_hits, 0);
        assert_eq!(decision.score, FENCED_CODE_WEIGHT);
        assert_eq!(decision.level, ThinkingLevel::Medium);

        // Fence (2) + debug keyword (1) + complexity bonus (1) = 4 -> High.
        let prompt = "this is broken, please debug it\n```rust\nfn main() { panic!() }\n```";
        let decision = score_adaptive_thinking(prompt, 2, 0);
        assert_eq!(
            decision.score,
            FENCED_CODE_WEIGHT + KEYWORD_WEIGHT + COMPLEXITY_BONUS,
            "{decision:?}"
        );
        assert_eq!(decision.level, ThinkingLevel::High, "{decision:?}");
    }

    #[test]
    fn refactor_prompt_is_high() {
        for prompt in [
            "refactor the storage layer carefully, it has grown unwieldy over time",
            "Please debug the failing session restore path carefully",
            "Audit the policy engine for security holes and report all findings",
            "Prove the compaction bound holds step by step with a derivation",
            "migrate the CLI to the new config schema carefully across all subcommands",
        ] {
            let decision = score_adaptive_thinking(prompt, 2, 0);
            assert!(
                decision.score >= SCORE_HIGH_MIN,
                "expected high score for {prompt:?}: {decision:?}"
            );
            assert_eq!(decision.level, ThinkingLevel::High, "for {prompt:?}");
        }
    }

    #[test]
    fn keyword_stuffing_is_capped() {
        let prompt =
            "refactor debug audit review migrate analyze design architecture prove benchmark";
        let decision = score_adaptive_thinking(prompt, 0, 0);
        assert!(decision.keyword_hits >= 4);
        assert_eq!(
            decision.score,
            MAX_KEYWORD_WEIGHT + COMPLEXITY_BONUS,
            "keyword weight must be capped: {decision:?}"
        );
        assert_eq!(decision.level, ThinkingLevel::High);
    }

    #[test]
    fn whole_word_matching_avoids_false_positives() {
        // `improve` must not match `prove`, `redesign` must not match `design`,
        // `reviews` must not match `review`.
        for prompt in ["improve this", "redesign the header", "automigration"] {
            let decision = score_adaptive_thinking(prompt, 0, 0);
            assert_eq!(decision.keyword_hits, 0, "for {prompt:?}: {decision:?}");
        }
        let decision = score_adaptive_thinking("improve this", 0, 0);
        assert_eq!(decision.level, ThinkingLevel::Low);
        // ... while the real words still match.
        assert_eq!(score_adaptive_thinking("prove it", 0, 0).keyword_hits, 1);
        assert_eq!(score_adaptive_thinking("redesign", 0, 0).keyword_hits, 0);
        assert_eq!(
            score_adaptive_thinking("design the api", 0, 0).keyword_hits,
            1
        );
    }

    #[test]
    fn many_tools_bump_the_level() {
        // Plain prompt: score 0 -> Low with a small registry.
        // Long-enough prompt with no markers at all: score 0 -> Low.
        let prompt = "Add a flag to the CLI and document it in the readme please.";
        let base = score_adaptive_thinking(prompt, 2, 0);
        assert_eq!(base.keyword_hits, 0, "{base:?}");
        assert_eq!(base.score, 0);
        assert_eq!(base.level, ThinkingLevel::Low);

        // 4+ tool definitions: +1, which leaves the Low band (score 0) ->
        // Medium.
        let bumped = score_adaptive_thinking(prompt, MANY_TOOLS, 0);
        assert_eq!(bumped.score, MANY_TOOLS_WEIGHT);
        assert!(bumped.score > base.score);
        assert_eq!(bumped.level, ThinkingLevel::Medium);

        // 8+ tool definitions adds a second point -> still Medium.
        let very_many = score_adaptive_thinking(prompt, VERY_MANY_TOOLS, 0);
        assert_eq!(very_many.score, MANY_TOOLS_WEIGHT + VERY_MANY_TOOLS_WEIGHT);
        assert_eq!(very_many.level, ThinkingLevel::Medium);

        // ... and a long session on top of that crosses into High.
        assert_eq!(
            resolve_adaptive_thinking(prompt, VERY_MANY_TOOLS, LONG_HISTORY),
            ThinkingLevel::High
        );
        // Big registry alone (with a longer, non-short prompt) is enough.
        let long_prompt = "Add a --verbose flag to the CLI and document it in the README.";
        assert_eq!(
            resolve_adaptive_thinking(long_prompt, VERY_MANY_TOOLS, 0),
            ThinkingLevel::Medium
        );
        assert_eq!(
            resolve_adaptive_thinking(long_prompt, VERY_MANY_TOOLS, LONG_HISTORY),
            ThinkingLevel::High
        );
    }

    #[test]
    fn long_history_bumps_the_level() {
        let prompt = "Add a flag to the CLI and document it in the readme.";
        let base = score_adaptive_thinking(prompt, 2, 2);
        let long = score_adaptive_thinking(prompt, 2, LONG_HISTORY);
        let very_long = score_adaptive_thinking(prompt, 2, VERY_LONG_HISTORY);
        assert!(long.score > base.score);
        assert!(very_long.score > long.score);
        assert_eq!(long.level, ThinkingLevel::Medium);
        assert_eq!(
            very_long.score,
            LONG_HISTORY_WEIGHT + VERY_LONG_HISTORY_WEIGHT
        );
        assert_eq!(very_long.level, ThinkingLevel::Medium);
        // A long session plus a big registry crosses into High.
        assert_eq!(
            resolve_adaptive_thinking(prompt, MANY_TOOLS, VERY_LONG_HISTORY),
            ThinkingLevel::High
        );
    }

    #[test]
    fn score_is_deterministic() {
        let prompt = "Debug the panic in `compaction.rs` and refactor it step by step";
        let first = score_adaptive_thinking(prompt, 12, 30);
        for _ in 0..10 {
            assert_eq!(score_adaptive_thinking(prompt, 12, 30), first);
        }
        assert_eq!(
            resolve_adaptive_thinking(prompt, 12, 30),
            resolve_adaptive_thinking(prompt, 12, 30)
        );
    }

    #[test]
    fn never_resolves_outside_the_four_levels() {
        let long = "x".repeat(5000);
        let prompts = [
            "",
            "hi",
            "what is 2+2?",
            "fix it",
            long.as_str(),
            "```\ncode\n```",
            "refactor architecture debug audit prove analyze",
        ];
        for prompt in prompts {
            let level = resolve_adaptive_thinking(prompt, 100, 100);
            assert!(
                ADAPTIVE_LEVELS.contains(&level),
                "{level:?} is not an adaptive level"
            );
        }
    }

    #[test]
    fn diagnostics_roundtrip() {
        clear_effective_thinking();
        assert_eq!(last_effective_thinking(), None);
        record_effective_thinking(ThinkingLevel::High);
        assert_eq!(last_effective_thinking(), Some(ThinkingLevel::High));
        record_effective_thinking(ThinkingLevel::Off);
        assert_eq!(last_effective_thinking(), Some(ThinkingLevel::Off));
        clear_effective_thinking();
        assert_eq!(last_effective_thinking(), None);
    }
}
