/**
 * Non-destructive cross-turn tool-result micro-compaction & duplicate-read dedup.
 *
 * Runs on the in-memory `transformContext` message view sent to the LLM — never
 * mutates persisted JSONL session entries or original message objects.
 *
 * Design invariants:
 * - Cache-friendly: stays a no-op on short sessions until total tool-result
 *   text exceeds `triggerToolChars` (unless an identical read is superseded).
 * - Always keeps the most recent `keepRecentToolResults` tool outputs verbatim.
 * - Never compacts error tool results (`isError === true`).
 * - Deduplicates earlier identical `read` calls when a later non-error `read`
 *   covers the same path and range.
 */

import type { AgentMessage } from "@porcupineai/agent-core";
import type { AssistantMessage, TextContent, ToolResultMessage } from "@porcupineai/ai";

export interface MicrocompactOptions {
	/** Keep the N most recent tool results verbatim. Default: 4. */
	keepRecentToolResults?: number;
	/** Minimum total tool-result chars across the conversation before older results compact. Default: 24,000. */
	triggerToolChars?: number;
	/** Minimum char length of an individual older tool result to compact. Default: 1,200. */
	minCharsToCompact?: number;
	/** Leading preview chars preserved in a compacted older tool result. Default: 240. */
	previewChars?: number;
}

export const DEFAULT_KEEP_RECENT_TOOL_RESULTS = 4;
export const DEFAULT_MICROCOMPACT_TRIGGER_CHARS = 24_000;
export const DEFAULT_MICROCOMPACT_MIN_CHARS = 1_200;
export const DEFAULT_MICROCOMPACT_PREVIEW_CHARS = 240;

function isToolResultMessage(msg: AgentMessage): msg is ToolResultMessage {
	return (msg as { role?: unknown }).role === "toolResult";
}

function isAssistantMessage(msg: AgentMessage): msg is AssistantMessage {
	return (msg as { role?: unknown }).role === "assistant";
}

function isTextBlock(block: unknown): block is TextContent {
	return typeof block === "object" && block !== null && (block as { type?: unknown }).type === "text";
}

function totalTextChars(content: readonly unknown[]): number {
	let sum = 0;
	for (const block of content) {
		if (isTextBlock(block)) {
			sum += block.text.length;
		}
	}
	return sum;
}

function extractLeadingText(content: readonly unknown[], maxChars: number): string {
	let out = "";
	for (const block of content) {
		if (!isTextBlock(block)) continue;
		const remaining = maxChars - out.length;
		if (remaining <= 0) break;
		out += block.text.slice(0, remaining);
	}
	return out.trimEnd();
}

interface ReadCallKey {
	path: string;
	signature: string;
}

function collectReadCallMap(messages: readonly AgentMessage[]): Map<string, ReadCallKey> {
	const map = new Map<string, ReadCallKey>();
	for (const msg of messages) {
		if (!isAssistantMessage(msg) || !Array.isArray(msg.content)) continue;
		for (const block of msg.content) {
			if (
				typeof block === "object" &&
				block !== null &&
				(block as { type?: unknown }).type === "toolCall" &&
				(block as { name?: unknown }).name === "read" &&
				typeof (block as { id?: unknown }).id === "string"
			) {
				const args = (block as { arguments?: Record<string, unknown> }).arguments;
				const rawPath = typeof args?.path === "string" ? args.path.trim() : "";
				if (!rawPath) continue;
				const offset = typeof args?.offset === "number" ? args.offset : "";
				const limit = typeof args?.limit === "number" ? args.limit : "";
				map.set((block as { id: string }).id, {
					path: rawPath,
					signature: `${rawPath}::${offset}::${limit}`,
				});
			}
		}
	}
	return map;
}

function replaceTextBlocks(msg: ToolResultMessage, replacementText: string): ToolResultMessage {
	const nonTextBlocks = msg.content.filter((b) => !isTextBlock(b));
	return {
		...msg,
		content: [{ type: "text", text: replacementText }, ...nonTextBlocks],
	};
}

/**
 * Return a context-window-optimized copy of `messages` with superseded earlier
 * file reads and stale oversized tool results deterministically compacted.
 * Returns the original array reference unchanged when nothing needs compaction.
 */
export function microcompactMessages(messages: AgentMessage[], options: MicrocompactOptions = {}): AgentMessage[] {
	if (messages.length === 0) return messages;

	const keepRecent = options.keepRecentToolResults ?? DEFAULT_KEEP_RECENT_TOOL_RESULTS;
	const triggerChars = options.triggerToolChars ?? DEFAULT_MICROCOMPACT_TRIGGER_CHARS;
	const minChars = options.minCharsToCompact ?? DEFAULT_MICROCOMPACT_MIN_CHARS;
	const previewChars = options.previewChars ?? DEFAULT_MICROCOMPACT_PREVIEW_CHARS;

	const toolResultIndices: number[] = [];
	let allToolChars = 0;

	for (let i = 0; i < messages.length; i++) {
		const msg = messages[i]!;
		if (isToolResultMessage(msg)) {
			toolResultIndices.push(i);
			allToolChars += totalTextChars(msg.content);
		}
	}

	if (toolResultIndices.length === 0) return messages;

	// 1. Find superseded duplicate `read` tool results (same path + offset + limit).
	const readCallMap = collectReadCallMap(messages);
	const latestReadBySignature = new Map<string, number>();
	for (const idx of toolResultIndices) {
		const msg = messages[idx] as ToolResultMessage;
		if (msg.isError || msg.toolName !== "read") continue;
		const key = readCallMap.get(msg.toolCallId);
		if (key) {
			latestReadBySignature.set(key.signature, idx);
		}
	}

	const shouldCompactOlder = allToolChars >= triggerChars && toolResultIndices.length > keepRecent;
	const cutoffOrdinal = Math.max(0, toolResultIndices.length - keepRecent);
	const olderIndexSet = new Set<number>(shouldCompactOlder ? toolResultIndices.slice(0, cutoffOrdinal) : []);

	let result: AgentMessage[] | null = null;

	for (const idx of toolResultIndices) {
		const msg = messages[idx] as ToolResultMessage;
		if (msg.isError) continue;

		const chars = totalTextChars(msg.content);
		if (chars === 0) continue;

		// Duplicate read superseding (even below triggerChars, saves duplicate full-file tokens)
		if (msg.toolName === "read") {
			const key = readCallMap.get(msg.toolCallId);
			if (key) {
				const latestIdx = latestReadBySignature.get(key.signature);
				if (latestIdx !== undefined && latestIdx > idx && chars >= 400) {
					if (!result) result = messages.slice();
					result[idx] = replaceTextBlocks(
						msg,
						`[superseded by later read of ${key.path} (${chars} chars omitted)]`,
					);
					continue;
				}
			}
		}

		// Older oversized tool output compaction
		if (olderIndexSet.has(idx) && chars >= minChars) {
			const preview = extractLeadingText(msg.content, previewChars);
			const omitted = Math.max(0, chars - preview.length);
			const stub = preview
				? `${preview}\n… [older ${msg.toolName} output compacted: ${omitted} chars omitted — re-run ${msg.toolName} if needed]`
				: `[older ${msg.toolName} output compacted: ${chars} chars omitted — re-run ${msg.toolName} if needed]`;
			if (!result) result = messages.slice();
			result[idx] = replaceTextBlocks(msg, stub);
		}
	}

	return result ?? messages;
}
