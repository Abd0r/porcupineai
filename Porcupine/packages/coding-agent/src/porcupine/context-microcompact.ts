/**
 * Non-destructive turn-aware 2-tier tool-result micro-compaction & duplicate-read dedup.
 *
 * Runs on the in-memory `transformContext` message view sent to the LLM — never
 * mutates persisted JSONL session entries or original message objects.
 *
 * Design invariants:
 * - Cache-friendly: stays a no-op on short sessions until total tool-result
 *   text exceeds `triggerToolChars` (unless an identical read is superseded).
 * - Turn-aware Tier 0 (latest tool-bearing turn): ALL tool results from the
 *   most recent turn stay 100% verbatim, even if the model issued 4+ parallel
 *   reads in one turn.
 * - Tier 1 (warm — previous 1 turn): bounded head+tail slice (`warmMaxChars`)
 *   so immediately preceding context stays useful without carrying 16 KB logs.
 * - Tier 2 (cold — 2+ turns ago): crisp 120-char head preview + omitted count
 *   + re-run hint.
 * - Never compacts error tool results (`isError === true`).
 * - Deduplicates earlier identical `read` calls when a later non-error `read`
 *   covers the same path and range.
 */

import type { AgentMessage } from "@porcupineai/agent-core";
import type { AssistantMessage, TextContent, ToolResultMessage } from "@porcupineai/ai";

export interface MicrocompactOptions {
	/**
	 * Optional legacy override: keep at least the N most recent tool results verbatim
	 * regardless of turn boundaries. When omitted, turn-aware tiering is used.
	 */
	keepRecentToolResults?: number;
	/** Number of most recent tool-bearing turns kept 100% verbatim. Default: 1. */
	keepRecentTurns?: number;
	/** Number of preceding turns kept in the warm bounded tier. Default: 1. */
	warmTurns?: number;
	/** Max chars retained per tool result in the warm tier. Default: 3,000. */
	warmMaxChars?: number;
	/** Minimum total tool-result chars across the conversation before tiering activates. Default: 16,000. */
	triggerToolChars?: number;
	/** Minimum char length of an individual cold-tier tool result to compact. Default: 800. */
	minCharsToCompact?: number;
	/** Leading preview chars preserved in a cold-tier compacted tool result. Default: 120. */
	previewChars?: number;
}

export const DEFAULT_KEEP_RECENT_TURNS = 1;
export const DEFAULT_WARM_TURNS = 1;
export const DEFAULT_WARM_MAX_CHARS = 2_400;
export const DEFAULT_MICROCOMPACT_TRIGGER_CHARS = 16_000;
export const DEFAULT_MICROCOMPACT_MIN_CHARS = 800;
export const DEFAULT_MICROCOMPACT_PREVIEW_CHARS = 120;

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

function joinTextBlocks(content: readonly unknown[]): string {
	let out = "";
	for (const block of content) {
		if (isTextBlock(block)) {
			out += block.text;
		}
	}
	return out;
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

function formatWarmSlice(content: readonly unknown[], toolName: string, maxChars: number): string {
	const full = joinTextBlocks(content);
	if (full.length <= maxChars) return full;
	const headBudget = Math.floor(maxChars * 0.72);
	const tailBudget = Math.max(0, maxChars - headBudget - 120);
	const head = full.slice(0, headBudget).trimEnd();
	const tail = tailBudget > 0 ? full.slice(full.length - tailBudget).trimStart() : "";
	const omitted = Math.max(0, full.length - head.length - tail.length);
	return tail
		? `${head}\n… [warm ${toolName} slice: ${omitted} middle chars omitted]\n${tail}`
		: `${head}\n… [warm ${toolName} slice: ${omitted} chars omitted]`;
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
 * Assign each toolResult message to a monotonically increasing tool-turn ordinal.
 * Consecutive toolResults belonging to the same assistant turn share the same
 * turn ordinal so parallel multi-file reads are never split across tiers.
 */
function assignToolTurns(messages: readonly AgentMessage[]): {
	toolEntries: Array<{ idx: number; turnOrdinal: number }>;
	totalToolTurns: number;
	allToolChars: number;
} {
	const toolEntries: Array<{ idx: number; turnOrdinal: number }> = [];
	let currentTurn = -1;
	let inToolBlock = false;
	let allToolChars = 0;

	for (let i = 0; i < messages.length; i++) {
		const msg = messages[i]!;
		if (isToolResultMessage(msg)) {
			if (!inToolBlock) {
				currentTurn++;
				inToolBlock = true;
			}
			toolEntries.push({ idx: i, turnOrdinal: currentTurn });
			allToolChars += totalTextChars(msg.content);
		} else {
			inToolBlock = false;
		}
	}

	return {
		toolEntries,
		totalToolTurns: currentTurn + 1,
		allToolChars,
	};
}

/**
 * Return a context-window-optimized copy of `messages` with superseded earlier
 * file reads and stale oversized tool results deterministically compacted using
 * turn-aware 2-tier retention.
 * Returns the original array reference unchanged when nothing needs compaction.
 */
export function microcompactMessages(messages: AgentMessage[], options: MicrocompactOptions = {}): AgentMessage[] {
	if (messages.length === 0) return messages;

	const keepRecentTurns = options.keepRecentTurns ?? DEFAULT_KEEP_RECENT_TURNS;
	const warmTurns = options.warmTurns ?? DEFAULT_WARM_TURNS;
	const warmMaxChars = options.warmMaxChars ?? DEFAULT_WARM_MAX_CHARS;
	const triggerChars = options.triggerToolChars ?? DEFAULT_MICROCOMPACT_TRIGGER_CHARS;
	const minChars = options.minCharsToCompact ?? DEFAULT_MICROCOMPACT_MIN_CHARS;
	const previewChars = options.previewChars ?? DEFAULT_MICROCOMPACT_PREVIEW_CHARS;

	const { toolEntries, totalToolTurns, allToolChars } = assignToolTurns(messages);
	if (toolEntries.length === 0) return messages;

	// 1. Find superseded duplicate `read` tool results (same path + offset + limit).
	const readCallMap = collectReadCallMap(messages);
	const latestReadBySignature = new Map<string, number>();
	for (const { idx } of toolEntries) {
		const msg = messages[idx] as ToolResultMessage;
		if (msg.isError || msg.toolName !== "read") continue;
		const key = readCallMap.get(msg.toolCallId);
		if (key) {
			latestReadBySignature.set(key.signature, idx);
		}
	}

	const shouldTierCompact = allToolChars >= triggerChars;
	const latestTurnOrdinal = totalToolTurns - 1;
	const verbatimTurnFloor = Math.max(0, latestTurnOrdinal - keepRecentTurns + 1);
	const warmTurnFloor = Math.max(0, verbatimTurnFloor - warmTurns);

	// Optional explicit tool-result count floor (preserves legacy caller behavior)
	const explicitRecentCount = options.keepRecentToolResults;
	const explicitProtectedSet =
		explicitRecentCount !== undefined
			? new Set(toolEntries.slice(Math.max(0, toolEntries.length - explicitRecentCount)).map((e) => e.idx))
			: undefined;

	let result: AgentMessage[] | null = null;

	for (const { idx, turnOrdinal } of toolEntries) {
		const msg = messages[idx] as ToolResultMessage;
		if (msg.isError) continue;

		const chars = totalTextChars(msg.content);
		if (chars === 0) continue;

		// Duplicate read superseding (runs even below triggerChars to eliminate duplicate full-file reads)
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

		if (!shouldTierCompact) continue;

		// Explicit legacy count override takes precedence when provided
		if (explicitProtectedSet) {
			if (explicitProtectedSet.has(idx)) continue;
			if (chars >= minChars) {
				const preview = extractLeadingText(msg.content, previewChars);
				const omitted = Math.max(0, chars - preview.length);
				const stub = preview
					? `${preview}\n… [older ${msg.toolName} output compacted: ${omitted} chars omitted — re-run ${msg.toolName} if needed]`
					: `[older ${msg.toolName} output compacted: ${chars} chars omitted — re-run ${msg.toolName} if needed]`;
				if (!result) result = messages.slice();
				result[idx] = replaceTextBlocks(msg, stub);
			}
			continue;
		}

		// Tier 0: latest turn(s) stay 100% verbatim (preserves parallel multi-file reads)
		if (turnOrdinal >= verbatimTurnFloor) {
			continue;
		}

		// Tier 1: warm previous turn(s) — bounded head+tail slice
		if (turnOrdinal >= warmTurnFloor) {
			if (chars > warmMaxChars) {
				if (!result) result = messages.slice();
				result[idx] = replaceTextBlocks(msg, formatWarmSlice(msg.content, msg.toolName, warmMaxChars));
			}
			continue;
		}

		// Tier 2: cold older turns — compact stub with short preview
		if (chars >= minChars) {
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
