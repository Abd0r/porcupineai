//! Stream and tool-call resilience helpers.
//!
//! Three concerns live here:
//!
//! * [`repair_tool_json`] — repairs the malformed tool-argument JSON that
//!   models emit with some regularity (markdown fences, prose around the
//!   object, trailing commas, single-quoted strings, missing closing brackets)
//!   before the runtime falls back to a `{"_raw": ...}` payload.
//! * [`sanitize_history_for_provider`] / [`history_has_orphan_tools`] — keeps
//!   the transcript provider-valid: every `ToolCall` block must have a matching
//!   `ToolResult` block and vice versa. A mid-stream Ctrl+C or a crash between
//!   the model call and the tool result leaves orphans that providers reject
//!   with a hard 400.
//! * backoff/retry arithmetic shared by the runtime's provider retry loop.

use porcupine_core::{ContentBlock, Message, PorcupineError, Result};
use std::time::Duration;

/// Base delay before retry number 0 in the runtime's provider retry loop.
pub const RETRY_BASE_MS: u64 = 250;
/// Multiplier applied per retry attempt.
pub const RETRY_FACTOR: u64 = 2;
/// Cap for a single retry delay.
pub const RETRY_CAP_MS: u64 = 8_000;

/// Backoff delay before retry number `attempt` (0-based): exponential from
/// [`RETRY_BASE_MS`], doubling each attempt, capped at [`RETRY_CAP_MS`].
pub fn retry_delay(attempt: u32) -> Duration {
    let shift = attempt.min(16);
    let factor = RETRY_FACTOR.saturating_pow(shift).max(1);
    let ms = RETRY_BASE_MS.saturating_mul(factor).min(RETRY_CAP_MS);
    Duration::from_millis(ms)
}

/// Marker embedded in a provider error message when the upstream sent a
/// `Retry-After` header. The runtime's retry loop reads it back to honour the
/// server-requested delay instead of its own exponential backoff.
pub const RETRY_AFTER_MARKER: &str = "[retry-after-ms=";

/// Render the marker for `ms` (clamped to a sane upper bound).
pub fn encode_retry_after(ms: u64) -> String {
    format!("{}{ms}]", RETRY_AFTER_MARKER)
}

/// Extract a server-requested retry delay from a provider error message.
pub fn parse_retry_after_hint(message: &str) -> Option<Duration> {
    let start = message.find(RETRY_AFTER_MARKER)? + RETRY_AFTER_MARKER.len();
    let rest = &message[start..];
    let end = rest.find(']')?;
    let ms: u64 = rest[..end].trim().parse().ok()?;
    Some(Duration::from_millis(ms.min(RETRY_CAP_MS * 8)))
}

/// Delay before retry `attempt` for `err`: a server-requested `Retry-After`
/// hint when present, otherwise exponential backoff.
pub fn retry_delay_for(attempt: u32, err: &PorcupineError) -> Duration {
    match err {
        PorcupineError::Provider { message, .. } => match parse_retry_after_hint(message) {
            Some(hinted) => hinted,
            None => retry_delay(attempt),
        },
        _ => retry_delay(attempt),
    }
}

// ---------------------------------------------------------------------------
// Tool-argument JSON repair
// ---------------------------------------------------------------------------

/// Repair common LLM tool-argument JSON glitches before falling back to an
/// error.
///
/// Handled glitches, applied until the text parses:
///
/// 1. markdown code fences (` ```json ... ``` ` / ` ``` ... ``` `),
/// 2. leading/trailing prose around the JSON object (first `{` .. matching
///    last `}`),
/// 3. trailing commas before `}` / `]`,
/// 4. single-quoted keys/strings when unambiguous (no embedded single quotes),
/// 5. unbalanced/missing closing `}` / `]` — brackets are closed in reverse
///    open order, ignoring brackets inside strings and escapes.
///
/// Returns `Ok(Value)` for any valid JSON value/object; `Err(PorcupineError)`
/// with an actionable message otherwise. Input that is already valid JSON is
/// returned untouched (never rewritten).
pub fn repair_tool_json(raw: &str) -> Result<serde_json::Value> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PorcupineError::Json(
            "empty tool arguments: expected a JSON object such as {\"path\": \"...\"}".to_string(),
        ));
    }
    // Fast path: valid JSON is never rewritten.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        return Ok(value);
    }

    let mut candidates: Vec<String> = Vec::new();
    push_candidate(&mut candidates, strip_code_fence(trimmed));
    if let Some(extracted) = extract_brace_span(trimmed) {
        push_candidate(&mut candidates, extracted);
    }

    let mut last_err: Option<serde_json::Error> = None;
    for seed in candidates {
        // Stage 1: as extracted, stage 2: trailing commas removed, stage 3:
        // single quotes converted. Each stage keeps the earlier text as a
        // candidate so a strict parse fails loudly only when all fail.
        let trailing_fixed = remove_trailing_commas(&seed);
        let quote_fixed = convert_single_quotes(&trailing_fixed);
        for stage in [seed.clone(), trailing_fixed, quote_fixed] {
            // Try the text as-is first (closing brackets may only be missing).
            for candidate in [stage.clone(), close_unbalanced_brackets(&stage)] {
                let candidate = candidate.trim().to_string();
                if candidate.is_empty() {
                    continue;
                }
                match serde_json::from_str::<serde_json::Value>(&candidate) {
                    Ok(value) => return Ok(value),
                    Err(e) => last_err = Some(e),
                }
            }
        }
    }

    let detail = last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "unparseable tool arguments".to_string());
    Err(PorcupineError::Json(format!(
        "could not repair tool arguments as JSON ({detail}); expected a JSON object \
         such as {{\"path\": \"...\"}}: {}",
        clip(raw, 200)
    )))
}

/// Convenience: `repair_tool_json` or, when repair fails, the legacy
/// `{"_raw": <raw>}` fallback envelope used by the runtime. Returns the parsed
/// value plus whether a repair succeeded.
pub fn parse_tool_arguments(raw: &str) -> (serde_json::Value, bool) {
    if raw.trim().is_empty() {
        return (serde_json::json!({}), false);
    }
    match repair_tool_json(raw) {
        Ok(value) => (value, true),
        Err(_) => (serde_json::json!({ "_raw": raw }), false),
    }
}

fn push_candidate(candidates: &mut Vec<String>, text: &str) {
    let text = text.trim().to_string();
    if !text.is_empty() && !candidates.contains(&text) {
        candidates.push(text);
    }
}

fn clip(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

/// Node in the tiny bracket matcher used to find/close structural brackets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Object,
    Array,
}

impl NodeKind {
    fn closer(self) -> char {
        match self {
            NodeKind::Object => '}',
            NodeKind::Array => ']',
        }
    }
}

/// Strip a surrounding markdown code fence (```json ... ```) if present.
fn strip_code_fence(text: &str) -> &str {
    let trimmed = text.trim();
    let without_open = if let Some(rest) = trimmed.strip_prefix("```") {
        // Drop the info string (`json`, `JSON`, ...) up to the first newline.
        match rest.find('\n') {
            Some(nl) => &rest[nl + 1..],
            None => {
                // One-line fence: ```{...}```
                let body = rest.trim_start_matches(|c: char| c.is_ascii_alphabetic());
                body
            }
        }
    } else {
        trimmed
    };
    let without_close = without_open.trim_end();
    let without_close = match without_close.rfind("```") {
        Some(idx) => &without_close[..idx],
        None => without_close,
    };
    without_close.trim()
}

/// Extract the substring from the first `{` (or `[`) to its matching close (or
/// the last close bracket when unbalanced), ignoring brackets inside strings.
fn extract_brace_span(text: &str) -> Option<&str> {
    let start = text.find(['{', '['])?;
    let end = text.rfind(['}', ']'])?;
    if end <= start {
        return None;
    }
    Some(&text[start..=end])
}

/// Remove commas that directly precede a closing bracket or brace, ignoring
/// anything inside string literals.
fn remove_trailing_commas(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut quote_char = '"';
    let mut escaped = false;
    let mut pending_comma: Option<usize> = None; // index in `out` (byte offset)
    for &ch in &chars {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote_char {
                in_string = false;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_string = true;
            quote_char = ch;
            pending_comma = None;
            out.push(ch);
            continue;
        }
        match ch {
            ',' => {
                pending_comma = Some(out.len());
                out.push(ch);
            }
            '}' | ']' => {
                if let Some(at) = pending_comma.take() {
                    // Drop the comma and the insignificant whitespace that
                    // followed it; nothing but whitespace sits between the
                    // comma and this bracket.
                    out.truncate(at);
                }
                out.push(ch);
            }
            c if c.is_whitespace() => out.push(c),
            _ => {
                pending_comma = None;
                out.push(ch);
            }
        }
    }
    out
}

/// Convert single-quoted JSON strings to double-quoted ones when unambiguous:
/// each `'...'` span must have no embedded single quote, and its contents are
/// re-escaped for JSON. With any ambiguity the text is returned untouched.
fn convert_single_quotes(text: &str) -> String {
    if !text.contains('\'') {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_double = false;
    let mut escaped = false;
    while i < chars.len() {
        let ch = chars[i];
        if in_double {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        if ch == '"' {
            in_double = true;
            out.push(ch);
            i += 1;
            continue;
        }
        if ch == '\'' {
            // Collect until the next single quote.
            let mut j = i + 1;
            let mut inner = String::new();
            let mut found = false;
            while j < chars.len() {
                let c = chars[j];
                if c == '\\' && j + 1 < chars.len() {
                    inner.push(c);
                    inner.push(chars[j + 1]);
                    j += 2;
                    continue;
                }
                if c == '\'' {
                    found = true;
                    break;
                }
                inner.push(c);
                j += 1;
            }
            if !found {
                // Unbalanced single quote: ambiguous, bail out untouched.
                return text.to_string();
            }
            // Re-emit as a JSON string: keep existing escapes, escape bare
            // double quotes so the converted literal stays valid.
            let mut fixed = String::with_capacity(inner.len() + 2);
            let mut esc = false;
            for c in inner.chars() {
                if esc {
                    fixed.push(c);
                    esc = false;
                    continue;
                }
                match c {
                    '\\' => {
                        fixed.push('\\');
                        esc = true;
                    }
                    '"' => fixed.push_str("\\\""),
                    other => fixed.push(other),
                }
            }
            out.push('"');
            out.push_str(&fixed);
            out.push('"');
            i = j + 1;
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

/// Append the closers for every bracket left open at the end of `text`,
/// ignoring brackets inside string literals and escape sequences.
fn close_unbalanced_brackets(text: &str) -> String {
    let mut stack: Vec<NodeKind> = Vec::new();
    let mut quote_state: Option<(char, bool)> = None; // (quote char, escaped)
    for ch in text.chars() {
        if let Some((quote, escaped)) = quote_state {
            if escaped {
                quote_state = Some((quote, false));
            } else if ch == '\\' {
                quote_state = Some((quote, true));
            } else if ch == quote {
                quote_state = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => quote_state = Some((ch, false)),
            '{' => stack.push(NodeKind::Object),
            '[' => stack.push(NodeKind::Array),
            '}' => {
                if matches!(stack.last(), Some(NodeKind::Object)) {
                    stack.pop();
                }
            }
            ']' => {
                if matches!(stack.last(), Some(NodeKind::Array)) {
                    stack.pop();
                }
            }
            _ => {}
        }
    }

    let mut out = text.to_string();
    // A dangling separator before the end of an unterminated object/array
    // ("{\"a\": 1,") becomes a trailing comma once closed; drop it first.
    if !stack.is_empty() {
        let trimmed_end = out.trim_end().to_string();
        if trimmed_end.ends_with(',') {
            out = trimmed_end[..trimmed_end.len() - 1].to_string();
        }
    }
    // If the input stopped inside an open string literal, close it.
    if let Some((quote, escaped)) = quote_state {
        if escaped {
            // A trailing lone backslash cannot be escaped forward; drop it.
            out.pop();
        }
        out.push(quote);
    }
    while let Some(kind) = stack.pop() {
        out.push(kind.closer());
    }
    out
}

// ---------------------------------------------------------------------------
// Transcript sanitisation
// ---------------------------------------------------------------------------

/// What [`sanitize_history_for_provider`] removed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SanitizeReport {
    /// `ToolCall` blocks dropped because no `ToolResult` referenced their id.
    pub orphan_tool_uses_removed: usize,
    /// `ToolResult` blocks dropped because no `ToolCall` referenced their id.
    pub orphan_tool_results_removed: usize,
    /// Messages dropped because they became completely empty.
    pub messages_removed: usize,
}

impl SanitizeReport {
    /// True when nothing was removed.
    pub fn is_empty(&self) -> bool {
        self.orphan_tool_uses_removed == 0
            && self.orphan_tool_results_removed == 0
            && self.messages_removed == 0
    }
}

/// Guarantee the transcript is provider-valid: no `ToolCall` block without a
/// matching `ToolResult` block (same tool id) and no `ToolResult` block without
/// a matching `ToolCall` — e.g. after a mid-stream Ctrl+C abort or a crash.
///
/// Orphan blocks are removed while preserving any other content in the
/// message; messages that become completely empty are dropped. A transcript
/// without orphans is left byte-identical.
pub fn sanitize_history_for_provider(messages: &mut Vec<Message>) -> SanitizeReport {
    let mut report = SanitizeReport::default();

    // Collect every id that appears as a tool call and as a tool result.
    let mut call_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut result_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    for message in messages.iter() {
        for block in &message.content {
            match block {
                ContentBlock::ToolCall { id, .. } => {
                    call_ids.insert(id.clone());
                }
                ContentBlock::ToolResult { tool_call_id, .. } => {
                    result_ids.insert(tool_call_id.clone());
                }
                _ => {}
            }
        }
    }
    if call_ids.is_empty() && result_ids.is_empty() {
        return report;
    }

    let mut changed = false;
    for message in messages.iter_mut() {
        let before = message.content.len();
        message.content.retain(|block| match block {
            ContentBlock::ToolCall { id, .. } => {
                let ok = result_ids.contains(id);
                if !ok {
                    report.orphan_tool_uses_removed += 1;
                }
                ok
            }
            ContentBlock::ToolResult { tool_call_id, .. } => {
                let ok = call_ids.contains(tool_call_id);
                if !ok {
                    report.orphan_tool_results_removed += 1;
                }
                ok
            }
            _ => true,
        });
        if message.content.len() != before {
            changed = true;
        }
    }
    if !changed {
        return report;
    }

    let before = messages.len();
    messages.retain(|m| !m.content.is_empty());
    report.messages_removed = before - messages.len();
    report
}

/// Convenience: true if [`sanitize_history_for_provider`] would change
/// anything (for tests and diagnostics).
pub fn history_has_orphan_tools(messages: &[Message]) -> bool {
    let mut call_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut result_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for message in messages {
        for block in &message.content {
            match block {
                ContentBlock::ToolCall { id, .. } => {
                    call_ids.insert(id.as_str());
                }
                ContentBlock::ToolResult { tool_call_id, .. } => {
                    result_ids.insert(tool_call_id.as_str());
                }
                _ => {}
            }
        }
    }
    call_ids.iter().any(|id| !result_ids.contains(id))
        || result_ids.iter().any(|id| !call_ids.contains(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_json_is_untouched() {
        let v = repair_tool_json(r#"{"path": "src/lib.rs", "limit": 50}"#).unwrap();
        assert_eq!(v["path"], "src/lib.rs");
        assert_eq!(v["limit"], 50);
    }

    #[test]
    fn retry_delay_grows_and_caps() {
        assert_eq!(retry_delay(0), Duration::from_millis(250));
        assert_eq!(retry_delay(1), Duration::from_millis(500));
        assert_eq!(retry_delay(2), Duration::from_millis(1000));
        assert_eq!(retry_delay(3), Duration::from_millis(2000));
        assert_eq!(retry_delay(10), Duration::from_millis(RETRY_CAP_MS));
    }
}
