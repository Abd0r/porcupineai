# Context Compaction & Prompt Caching

Porcupine uses a **3-tier compaction pipeline** that keeps long sessions compact (e.g. collapsing millions of stale tokens into a few thousand) without breaking KV prompt caches or losing your full history.

## When It Triggers

Auto-compaction runs before a request when estimated transcript tokens exceed:

```text
effective_limit = min(auto_compact_threshold * context_window, auto_compact_max_tokens)
```

- `auto_compact_max_tokens` defaults to `100,000` (configurable in `/settings`; `0` uses a pure percentage of the context window).
- **Hysteresis (`60%`):** while under the limit, Porcupine **never mutates history** so provider KV prompt caches stay hot. When compaction fires, it targets below `60%` of `effective_limit` so the next 20–40 steps stay append-only.
- Trigger compaction manually anytime with `/compact`.

## The 3 Tiers

1. **Micro-compaction (zero LLM cost)**
   - Keeps recent turns untouched and truncates old verbose tool outputs.
   - If that brings the session below the `60%` target (and `/compact` wasn't forced), compaction stops with zero extra tokens spent.

2. **Checkpoint compaction (structured LLM summary)**
   - When older history before the recent boundary is substantial, Porcupine generates a structured handoff summary covering:
     - **Goal**
     - **Decisions & Preferences**
     - **Progress & Verified State**
     - **Open Work**
   - Separately, it deterministically extracts deduplicated **Read files** and **Modified files** from dropped tool calls so file paths are never forgotten or hallucinated.
   - Replaces older non-system messages with a single `<compaction_checkpoint>…</compaction_checkpoint>` message while keeping recent turns verbatim.
   - Uses `temperature`-free calls on reasoning models and low reasoning effort where supported (e.g. `openai-codex`).

3. **Strong compaction (deterministic fallback)**
   - Runs if the LLM summarizer errors, times out, or returns empty.
   - Idempotently prunes stale tool outputs, old thinking blocks, and old images while keeping user/assistant text intact.

## Why History Stays Safe

- **Full transcript stays on disk:** compaction only reshapes the active in-memory prompt window; your complete history remains in SQLite (`~/.porcupine-rs/sessions.db`) for `session_search` and `/rewind`.
- **Clean boundaries:** recent turns and active `tool_call` / `tool_result` pairs are never split.
- **Pinned context is untouched:** the system prompt, optional `AGENTS.md`, durable memory (`USER.md`, `MEMORY.md`, `LEARNING.md`), skills index, and repo map sit outside the compacted region.

> **Tip:** Save durable facts you always want remembered in `memory` (`MEMORY.md` / `USER.md`) — deep fine-grained details older than the recent window may be condensed in the checkpoint summary.
