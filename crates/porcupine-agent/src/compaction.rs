//! Deterministic micro-compaction for the agent transcript.
//!
//! Compaction here is *pruning*, not summarizing: it keeps the recent turns
//! intact and shrinks stale, verbose tool output so long agent loops do not
//! blow the model context window. Nothing is ever invented or faked — pruned
//! content is replaced with an explicit marker that records the byte size.

use porcupine_core::{ContentBlock, Message, Role};

/// Realistic token estimate for one vision image attachment (matches typical
/// tiled vision encoder cost on Anthropic/OpenAI/Gemini rather than raw base64 length).
pub const IMAGE_TOKEN_ESTIMATE: u64 = 1_600;
/// Prefix written by [`pruned_marker`] — checked for idempotency so already-pruned
/// tool results are never re-mutated on subsequent compaction passes.
pub const PRUNED_TOOL_PREFIX: &str = "[tool output pruned:";
/// Marker written when an old thinking block is stripped during strong compaction.
pub const PRUNED_THINKING_MARKER: &str = "[thinking removed during compaction]";
/// Marker written when an old image attachment is dropped during strong compaction.
pub const PRUNED_IMAGE_MARKER: &str = "[image pruned during compaction — re-read file if needed]";
/// Prefix for LLM-generated checkpoint summary messages.
pub const CHECKPOINT_TAG_OPEN: &str = "<compaction_checkpoint>";

/// Rough token estimate for a message: ~4 characters per token over the
/// serialized text payload plus a fixed vision-tile budget per image.
pub fn estimate_tokens(msg: &Message) -> u64 {
    let mut chars = 0usize;
    let mut image_tokens = 0u64;
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => chars += text.chars().count(),
            ContentBlock::Thinking {
                thinking,
                signature,
                ..
            } => {
                chars += thinking.chars().count()
                    + signature.as_deref().unwrap_or("").chars().count();
            }
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
            } => {
                chars += id.chars().count()
                    + name.chars().count()
                    + serde_json::to_string(arguments)
                        .map(|s| s.chars().count())
                        .unwrap_or(0);
            }
            ContentBlock::ToolResult { content, .. } => chars += content.chars().count() + 32,
            ContentBlock::Image { .. } => image_tokens += IMAGE_TOKEN_ESTIMATE,
        }
    }
    // Per-message framing overhead (role, separator tokens).
    let total = chars + 16;
    (total as u64).div_ceil(4) + image_tokens
}

/// Sum of [`estimate_tokens`] over the transcript.
pub fn estimate_transcript_tokens(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_tokens).sum()
}

/// Marker written in place of pruned tool output.
pub fn pruned_marker(original_bytes: usize) -> String {
    format!(
        "[tool output pruned: {original_bytes} bytes — re-run the tool if the content is needed again]"
    )
}

/// Message kinds compaction is allowed to touch.
fn is_protected(msg: &Message) -> bool {
    matches!(msg.role, Role::System)
}

fn has_tracer(msg: &Message) -> bool {
    match msg.role {
        // System instructions are never pruned.
        Role::System => true,
        // User text always survives (even when empty-ish).
        Role::User => msg.content.iter().any(|b| b.is_text()),
        // Tool messages must still carry a result block so the transcript keeps
        // its tool_call_id pairing (providers reject orphaned tool calls).
        Role::Tool => msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. })),
        Role::Assistant => true,
    }
}

/// Start index of the "recent" region that must stay untouched.
///
/// A "turn" starts at a user message; inside one long agent turn every
/// assistant message that issued tool calls also starts a fresh cycle, so both
/// count as turn boundaries. Everything before `keep_recent_turns` boundaries
/// is prunable, and the last two messages always survive untouched.
pub fn recent_boundary(messages: &[Message], keep_recent_turns: usize) -> usize {
    let floor = messages.len().saturating_sub(2);
    if keep_recent_turns == 0 {
        return floor;
    }
    let mut boundary = floor;
    let mut seen = 0usize;
    let mut idx = messages.len();
    while idx > 0 {
        idx -= 1;
        let starts_turn = messages[idx].role == Role::User
            || (messages[idx].role == Role::Assistant && messages[idx].has_tool_calls());
        if starts_turn {
            seen += 1;
            boundary = idx;
            if seen >= keep_recent_turns {
                break;
            }
        }
    }
    boundary.min(floor)
}

/// Prune stale, verbose tool output and (optionally) older thinking blocks.
///
/// * `keep_recent_turns`: number of trailing turns kept fully intact (min 2).
/// * `min_chars`: tool results longer than this in the older region are pruned.
/// * `keep_thinking`: keep thinking blocks untouched even in the old region.
///
/// Returns the number of modified content blocks.
pub fn prune(
    messages: &mut [Message],
    keep_recent_turns: usize,
    min_chars: usize,
    keep_thinking: bool,
) -> usize {
    let boundary = recent_boundary(messages, keep_recent_turns.max(1).max(2));
    let mut pruned = 0usize;
    for msg in messages.iter_mut().take(boundary) {
        if is_protected(msg) {
            continue;
        }
        for block in msg.content.iter_mut() {
            match block {
                ContentBlock::ToolResult { content, .. } => {
                    if content.starts_with(PRUNED_TOOL_PREFIX) {
                        continue;
                    }
                    let len = content.chars().count();
                    if len > min_chars {
                        *content = pruned_marker(content.len());
                        pruned += 1;
                    }
                }
                ContentBlock::Thinking {
                    thinking,
                    signature,
                    redacted,
                } if !keep_thinking
                    && !thinking.is_empty()
                    && thinking != PRUNED_THINKING_MARKER =>
                {
                    *thinking = PRUNED_THINKING_MARKER.to_string();
                    // Clear cryptographic signature so Anthropic never sees mutated
                    // thinking text paired with the original signature (HTTP 400).
                    *signature = None;
                    *redacted = None;
                    pruned += 1;
                }
                ContentBlock::Image { .. } if !keep_thinking => {
                    *block = ContentBlock::text(PRUNED_IMAGE_MARKER);
                    pruned += 1;
                }
                _ => {}
            }
        }
    }
    pruned
}

/// Prune stale tool output older than `keep_recent_turns`: any tool result in
/// the old region longer than `max_tool_chars` characters is replaced by a
/// `[tool output pruned: N bytes]` marker.
///
/// Never prunes system messages or user text, and always keeps the last two
/// turns untouched. `tool_call_id` pairing is preserved so providers never see
/// orphaned tool calls. Returns the number of pruned entries.
#[allow(clippy::ptr_arg)] // signature fixed by the crate contract
pub fn micro_compact(
    messages: &mut Vec<Message>,
    keep_recent_turns: usize,
    max_tool_chars: usize,
) -> usize {
    let boundary = recent_boundary(messages, keep_recent_turns.max(2));
    let mut pruned = 0usize;
    for msg in messages.iter_mut().take(boundary) {
        if is_protected(msg) {
            continue;
        }
        for block in msg.content.iter_mut() {
            if let ContentBlock::ToolResult { content, .. } = block {
                if content.starts_with(PRUNED_TOOL_PREFIX) {
                    continue;
                }
                let len = content.chars().count();
                if len > max_tool_chars {
                    *content = pruned_marker(content.len());
                    pruned += 1;
                }
            }
        }
    }
    pruned
}

/// Stronger compaction used when the prompt crosses the auto-compact
/// threshold: old tool output collapses to a marker and old thinking blocks
/// are dropped entirely.
#[allow(clippy::ptr_arg)] // keeps the public helper symmetric with `micro_compact`
pub fn strong_compact(messages: &mut Vec<Message>, keep_recent_turns: usize) -> usize {
    prune(messages, keep_recent_turns.max(2), 0, false)
}

/// Count of tool-result blocks and their total byte size (used for the
/// compaction event summary).
pub fn tool_output_stats(messages: &[Message]) -> (usize, usize) {
    let mut count = 0usize;
    let mut bytes = 0usize;
    for msg in messages {
        if !has_tracer(msg) {
            continue;
        }
        for block in &msg.content {
            if let ContentBlock::ToolResult { content, .. } = block {
                count += 1;
                bytes += content.len();
            }
        }
    }
    (count, bytes)
}

/// System instructions for the lightweight LLM checkpoint summarizer.
pub const CHECKPOINT_SUMMARIZER_SYSTEM: &str = "\
You are a concise session compactor. Produce a factual, structured handoff summary of the \
older conversation turns so the coding agent can continue seamlessly without re-reading \
the dropped history. Never invent facts, paths, or test results. Keep the summary under \
900 words using these sections:\n\
- **Goal**: what the user is trying to accomplish\n\
- **Decisions & Preferences**: explicit user choices and constraints\n\
- **Progress & Verified State**: concrete work completed, commands/tests run, key findings\n\
- **Open Work**: remaining tasks, blockers, or next steps";

/// Extract deduplicated `(read_files, modified_files)` paths from tool calls in `messages`.
pub fn extract_file_ops(messages: &[Message]) -> (Vec<String>, Vec<String>) {
    let mut read = std::collections::BTreeSet::new();
    let mut modified = std::collections::BTreeSet::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::ToolCall {
                name, arguments, ..
            } = block
            {
                let path = arguments
                    .get("path")
                    .or_else(|| arguments.get("file_path"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(p) = path {
                    match name.as_str() {
                        "read" => {
                            read.insert(p.to_string());
                        }
                        "write" | "edit" => {
                            modified.insert(p.to_string());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    (read.into_iter().collect(), modified.into_iter().collect())
}

/// Serialize older turns into a bounded prompt (max ~32k chars) for checkpoint
/// summarization, omitting raw base64 image payloads and thinking traces.
pub fn build_summarization_prompt(older_messages: &[Message]) -> String {
    const MAX_CHARS: usize = 32_000;
    const PER_BLOCK_CAP: usize = 1_200;
    let mut out = String::from("Summarize the following earlier conversation turns:\n\n");
    for msg in older_messages {
        if out.len() >= MAX_CHARS {
            out.push_str("\n… [earlier turns truncated for summarizer budget]\n");
            break;
        }
        let role = match msg.role {
            Role::System => "SYSTEM",
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
            Role::Tool => "TOOL",
        };
        let mut pieces = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } if !text.trim().is_empty() => {
                    pieces.push(truncate_str(text.trim(), PER_BLOCK_CAP));
                }
                ContentBlock::ToolCall {
                    name, arguments, ..
                } => {
                    let args = serde_json::to_string(arguments).unwrap_or_default();
                    pieces.push(format!("[call {name}({})]", truncate_str(&args, 240)));
                }
                ContentBlock::ToolResult {
                    tool_name,
                    content,
                    is_error,
                    ..
                } => {
                    let tn = tool_name.as_deref().unwrap_or("tool");
                    let err_tag = if *is_error { " ERROR" } else { "" };
                    pieces.push(format!(
                        "[result {tn}{err_tag}: {}]",
                        truncate_str(content.trim(), 400)
                    ));
                }
                ContentBlock::Image { mime_type, .. } => {
                    pieces.push(format!("[image attachment ({mime_type})]"));
                }
                ContentBlock::Thinking { .. } | ContentBlock::Text { .. } => {}
            }
        }
        if !pieces.is_empty() {
            out.push_str(role);
            out.push_str(": ");
            out.push_str(&pieces.join(" "));
            out.push('\n');
        }
    }
    out
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

/// Replace `messages[..boundary]` (preserving any leading `Role::System` messages)
/// with a single structured `<compaction_checkpoint>` user message.
///
/// Returns the number of replaced messages.
pub fn apply_checkpoint_summary(
    messages: &mut Vec<Message>,
    boundary: usize,
    summary: &str,
    read_files: &[String],
    modified_files: &[String],
) -> usize {
    let boundary = boundary.min(messages.len());
    let first_non_system = messages
        .iter()
        .take(boundary)
        .position(|m| m.role != Role::System)
        .unwrap_or(boundary);
    if first_non_system >= boundary {
        return 0;
    }
    let replaced = boundary - first_non_system;
    let mut body = String::new();
    body.push_str(CHECKPOINT_TAG_OPEN);
    body.push('\n');
    body.push_str(summary.trim());
    if !modified_files.is_empty() {
        body.push_str("\n\n**Modified files**: ");
        body.push_str(&modified_files.join(", "));
    }
    if !read_files.is_empty() {
        body.push_str("\n**Read files**: ");
        body.push_str(&read_files.join(", "));
    }
    body.push_str("\n</compaction_checkpoint>");

    let checkpoint = Message::user(body);
    messages.splice(first_non_system..boundary, std::iter::once(checkpoint));
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tool_msg(id: &str, content: &str) -> Message {
        Message::new(
            Role::Tool,
            vec![ContentBlock::tool_result(
                id,
                Some("read".to_string()),
                content,
                false,
            )],
        )
    }

    fn build_transcript(payload_chars: usize, turns: usize) -> Vec<Message> {
        let mut msgs = vec![Message::system("SYS-PROMPT")];
        for t in 0..turns {
            msgs.push(Message::user(format!("user turn {t}")));
            msgs.push(Message::new(
                Role::Assistant,
                vec![
                    ContentBlock::thinking("thinking about the next tool"),
                    ContentBlock::tool_call(
                        format!("call-{t}"),
                        "read",
                        serde_json::json!({"path": "x"}),
                    ),
                ],
            ));
            msgs.push(tool_msg(&format!("call-{t}"), &"x".repeat(payload_chars)));
        }
        msgs
    }

    #[test]
    fn estimate_tokens_is_chars_over_four() {
        let msg = Message::user("abcdefgh");
        // 8 chars + 16 framing = 24 / 4 = 6
        assert_eq!(estimate_tokens(&msg), 6);
        let long = Message::user("a".repeat(400));
        assert!(estimate_tokens(&long) >= 100);
    }

    #[test]
    fn micro_compact_prunes_only_old_verbose_tool_output() {
        let mut msgs = build_transcript(5000, 8);
        let before: Vec<String> = msgs.iter().map(|m| m.text()).collect();
        let pruned = micro_compact(&mut msgs, 4, 2000);
        assert!(pruned > 0, "expected old tool outputs to be pruned");

        // system prompt and all user text survive verbatim
        assert_eq!(msgs[0].text(), "SYS-PROMPT");
        for (i, m) in msgs.iter().enumerate() {
            if m.role == Role::User {
                assert_eq!(m.text(), before[i]);
            }
        }

        // recent turns untouched
        let boundary = recent_boundary(&msgs, 4);
        for m in &msgs[boundary..] {
            if m.role == Role::Tool {
                let len = match &m.content[0] {
                    ContentBlock::ToolResult { content, .. } => content.chars().count(),
                    _ => unreachable!(),
                };
                assert_eq!(len, 5000, "recent tool output must be untouched");
            }
        }

        // old tool output is marked
        let old = msgs
            .iter()
            .skip(1)
            .find(|m| m.role == Role::Tool)
            .expect("old tool message");
        let content = match &old.content[0] {
            ContentBlock::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(
            content.contains("[tool output pruned: 5000 bytes"),
            "{content}"
        );
        // tool_call_id pairing preserved
        assert!(matches!(
            &old.content[0],
            ContentBlock::ToolResult { tool_call_id, .. } if tool_call_id == "call-0"
        ));
    }

    #[test]
    fn micro_compact_honours_max_tool_chars_threshold() {
        let mut msgs = build_transcript(4000, 8);
        let pruned = micro_compact(&mut msgs, 4, 200);
        assert!(pruned > 0);
        let old = msgs
            .iter()
            .skip(1)
            .find(|m| m.role == Role::Tool)
            .expect("old tool message");
        let content = match &old.content[0] {
            ContentBlock::ToolResult { content, .. } => content.clone(),
            _ => unreachable!(),
        };
        assert!(
            content.contains("[tool output pruned: 4000 bytes"),
            "{content}"
        );
        // With a generous threshold nothing is touched.
        let mut untouched = build_transcript(50, 8);
        assert_eq!(micro_compact(&mut untouched, 4, 2000), 0);
    }

    #[test]
    fn micro_compact_noop_on_short_transcript() {
        let mut msgs = build_transcript(10, 2);
        let snapshot = msgs.clone();
        assert_eq!(micro_compact(&mut msgs, 4, 2000), 0);
        assert_eq!(msgs, snapshot);
    }

    #[test]
    fn strong_compact_removes_old_thinking_but_keeps_recent() {
        let mut msgs = build_transcript(100, 8);
        let pruned = strong_compact(&mut msgs, 4);
        assert!(pruned > 0);
        // old thinking wiped
        let old_thinking = match &msgs[2].content[0] {
            ContentBlock::Thinking { thinking, .. } => thinking.clone(),
            _ => unreachable!(),
        };
        assert!(old_thinking.contains("thinking removed"));
        // recent thinking intact
        let boundary = recent_boundary(&msgs, 4);
        let recent_assistant = msgs[boundary..]
            .iter()
            .find(|m| m.role == Role::Assistant)
            .expect("recent assistant message");
        assert!(recent_assistant.thinking().contains("thinking about"));
        // system + users untouched
        assert_eq!(msgs[0].text(), "SYS-PROMPT");
    }

    #[test]
    fn recent_boundary_keeps_at_least_two_messages() {
        let msgs = vec![Message::user("a"), Message::assistant_text("b")];
        assert_eq!(recent_boundary(&msgs, 4), 0);
        assert_eq!(recent_boundary(&msgs, 0), 0);
    }

    #[test]
    fn pruning_never_touches_system_or_user_text() {
        let mut msgs = vec![
            Message::system("s".repeat(10_000)),
            Message::user("u".repeat(10_000)),
        ];
        assert_eq!(micro_compact(&mut msgs, 4, 10), 0);
        assert_eq!(msgs[0].text().len(), 10_000);
        assert_eq!(msgs[1].text().len(), 10_000);
    }

    #[test]
    fn tool_output_stats_counts_blocks() {
        let msgs = build_transcript(100, 3);
        let (count, bytes) = tool_output_stats(&msgs);
        assert_eq!(count, 3);
        assert_eq!(bytes, 300);
    }

    #[test]
    fn estimate_tokens_uses_fixed_vision_budget_not_raw_base64() {
        let huge_b64 = "A".repeat(2_200_000);
        let msg = Message::new(
            Role::User,
            vec![
                ContentBlock::text("screenshot"),
                ContentBlock::image("image/png", huge_b64),
            ],
        );
        let est = estimate_tokens(&msg);
        assert!(
            (IMAGE_TOKEN_ESTIMATE..IMAGE_TOKEN_ESTIMATE + 50).contains(&est),
            "expected ~{IMAGE_TOKEN_ESTIMATE} tokens, got {est}"
        );
    }

    #[test]
    fn strong_compact_is_strictly_idempotent_and_prunes_old_images() {
        let mut msgs = build_transcript(3000, 8);
        msgs.insert(
            2,
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("attached"),
                    ContentBlock::image("image/png", "iVBORw0KGgo=".to_string()),
                ],
            ),
        );
        let first = strong_compact(&mut msgs, 4);
        assert!(first > 0);
        // Old image should be replaced with text marker.
        assert!(!msgs[2]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::Image { .. })));
        // Second pass must mutate ZERO entries (protecting KV cache).
        let second = strong_compact(&mut msgs, 4);
        assert_eq!(second, 0, "strong_compact must be strictly idempotent");
    }

    #[test]
    fn apply_checkpoint_summary_replaces_old_turns_and_preserves_recent() {
        let mut msgs = build_transcript(500, 8);
        let boundary = recent_boundary(&msgs, 4);
        let expected_recent = msgs[boundary..].to_vec();
        let (read_files, modified_files) = extract_file_ops(&msgs[..boundary]);
        assert_eq!(read_files, vec!["x".to_string()]);
        assert!(modified_files.is_empty());

        let replaced = apply_checkpoint_summary(
            &mut msgs,
            boundary,
            "Goal: test checkpointing.",
            &read_files,
            &modified_files,
        );
        assert!(replaced > 0);
        assert_eq!(msgs[0].role, Role::System);
        assert_eq!(msgs[1].role, Role::User);
        assert!(msgs[1].text().contains(CHECKPOINT_TAG_OPEN));
        assert!(msgs[1].text().contains("Read files"));
        assert_eq!(&msgs[2..], &expected_recent[..]);
    }
}
