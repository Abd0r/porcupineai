import type { AgentMessage } from "@porcupineai/agent-core";
import { Type } from "typebox";
import { describe, expect, test } from "vitest";
import { buildSystemPrompt, formatCurrentDateTimeContext } from "../src/core/system-prompt.ts";
import { compactToolSchema } from "../src/porcupine/compact-tool-schema.ts";
import { microcompactMessages } from "../src/porcupine/context-microcompact.ts";
import { pruneToolResultContent, stripAnsiAndCompactLines } from "../src/porcupine/tool-result-pruner.ts";

function makeToolResult(toolCallId: string, toolName: string, text: string, isError = false): AgentMessage {
	return {
		role: "toolResult",
		toolCallId,
		toolName,
		content: [{ type: "text", text }],
		isError,
		timestamp: Date.now(),
	} as AgentMessage;
}

function makeReadAssistantCall(toolCallId: string, path: string): AgentMessage {
	return {
		role: "assistant",
		content: [{ type: "toolCall", id: toolCallId, name: "read", arguments: { path } }],
		api: "openai-responses",
		provider: "openai",
		model: "gpt-5",
		usage: {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
		stopReason: "toolUse",
		timestamp: Date.now(),
	} as AgentMessage;
}

describe("token efficiency", () => {
	test("formatCurrentDateTimeContext is day-stable for KV prompt caching", () => {
		const morning = new Date("2026-12-15T08:15:00.000Z");
		const slightlyLater = new Date("2026-12-15T08:45:00.000Z");
		expect(formatCurrentDateTimeContext(morning)).toBe(formatCurrentDateTimeContext(slightlyLater));
	});

	test("buildSystemPrompt bounds oversized project context files with heading outline", () => {
		const hugeAgents = `${"# Guide\n".padEnd(13_000, "x")}\n## Releasing\nRelease steps here.\n## Security\nSec notes.`;
		const bounded = buildSystemPrompt({
			cwd: "/tmp/repo",
			contextFiles: [{ path: "/tmp/repo/AGENTS.md", content: hugeAgents }],
			skipMemory: true,
			maxProjectContextFileChars: 12_000,
		});
		expect(bounded).toContain("Truncated");
		expect(bounded).toContain("Omitted sections: Releasing | Security");
		expect(bounded).toContain('read("/tmp/repo/AGENTS.md")');

		const unbounded = buildSystemPrompt({
			cwd: "/tmp/repo",
			contextFiles: [{ path: "/tmp/repo/AGENTS.md", content: hugeAgents }],
			skipMemory: true,
			maxProjectContextFileChars: 0,
		});
		expect(unbounded).not.toContain("Truncated");
		expect(unbounded).toContain("Release steps here.");
	});

	test("compactToolSchema collapses TypeBox literal anyOf into enum and drops redundant description", () => {
		const raw = Type.Object({
			action: Type.Union([Type.Literal("list"), Type.Literal("create"), Type.Literal("show")], {
				description: "list | create | show",
			}),
			title: Type.Optional(Type.String({ description: "Task title" })),
		});
		const rawJson = JSON.stringify(raw);
		const compacted = compactToolSchema(raw) as Record<string, any>;
		const compactedJson = JSON.stringify(compacted);

		expect(compacted.properties.action).toEqual({
			type: "string",
			enum: ["list", "create", "show"],
		});
		expect(compacted.properties.title.description).toBe("Task title");
		expect(compactedJson.length).toBeLessThan(rawJson.length);
	});

	test("microcompactMessages leaves short sessions untouched (reference identity)", () => {
		const msgs: AgentMessage[] = [makeToolResult("c1", "bash", "ok"), makeToolResult("c2", "read", "small file")];
		expect(microcompactMessages(msgs)).toBe(msgs);
	});

	test("microcompactMessages compacts stale oversized tool outputs while preserving recent and error results", () => {
		const big = "line\n".repeat(1500); // 7500 chars
		const msgs: AgentMessage[] = [
			makeToolResult("c1", "bash", big, false),
			makeToolResult("c2", "bash", big, true), // error: must stay verbatim
			makeToolResult("c3", "read", big, false),
			makeToolResult("c4", "read", big, false),
			makeToolResult("c5", "read", big, false),
			makeToolResult("c6", "read", big, false),
		];
		const out = microcompactMessages(msgs, {
			keepRecentToolResults: 4,
			triggerToolChars: 10_000,
			minCharsToCompact: 1_200,
		});

		expect(out).not.toBe(msgs);
		// Original array & message are not mutated
		expect((msgs[0] as any).content[0].text.length).toBe(big.length);
		// c1 (older, non-error) compacted
		expect((out[0] as any).content[0].text).toContain("older bash output compacted");
		expect((out[0] as any).content[0].text.length).toBeLessThan(500);
		// c2 (older, error) preserved verbatim
		expect((out[1] as any).content[0].text.length).toBe(big.length);
		// c3..c6 (recent 4) preserved verbatim
		for (let i = 2; i < 6; i++) {
			expect((out[i] as any).content[0].text.length).toBe(big.length);
		}
	});

	test("microcompactMessages deduplicates earlier identical read results", () => {
		const fileBody = "const a = 1;\n".repeat(100);
		const msgs: AgentMessage[] = [
			makeReadAssistantCall("r1", "src/app.ts"),
			makeToolResult("r1", "read", fileBody),
			makeReadAssistantCall("r2", "src/app.ts"),
			makeToolResult("r2", "read", fileBody),
		];
		const out = microcompactMessages(msgs);
		expect((out[1] as any).content[0].text).toContain("superseded by later read of src/app.ts");
		expect((out[3] as any).content[0].text).toBe(fileBody);
	});

	test("turn-aware 2-tier micro-compaction keeps parallel reads verbatim and compresses 20-turn history under 5K tokens", () => {
		const big = "export function fn() { return 42; }\n".repeat(220); // ~7920 chars
		const msgs: AgentMessage[] = [];
		// 19 earlier sequential turns
		for (let i = 0; i < 19; i++) {
			const id = `c_${i}`;
			msgs.push(makeReadAssistantCall(id, `src/f${i % 6}.ts`));
			msgs.push(makeToolResult(id, i % 3 === 2 ? "bash" : "read", big));
		}
		// Final turn (turn 20): 4 parallel reads in the SAME assistant turn — all 4 must stay verbatim!
		msgs.push({
			role: "assistant",
			content: [
				{ type: "toolCall", id: "p1", name: "read", arguments: { path: "src/a.ts" } },
				{ type: "toolCall", id: "p2", name: "read", arguments: { path: "src/b.ts" } },
				{ type: "toolCall", id: "p3", name: "read", arguments: { path: "src/c.ts" } },
				{ type: "toolCall", id: "p4", name: "read", arguments: { path: "src/d.ts" } },
			],
			api: "openai-responses",
			provider: "openai",
			model: "gpt-5",
			usage: {
				input: 0,
				output: 0,
				cacheRead: 0,
				cacheWrite: 0,
				totalTokens: 0,
				cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
			},
			stopReason: "toolUse",
			timestamp: Date.now(),
		} as AgentMessage);
		msgs.push(makeToolResult("p1", "read", "alpha"));
		msgs.push(makeToolResult("p2", "read", "beta"));
		msgs.push(makeToolResult("p3", "read", "gamma"));
		msgs.push(makeToolResult("p4", "read", "delta"));

		const out = microcompactMessages(msgs);
		// All 4 parallel reads from latest turn stay verbatim
		expect((out[out.length - 4] as any).content[0].text).toBe("alpha");
		expect((out[out.length - 3] as any).content[0].text).toBe("beta");
		expect((out[out.length - 2] as any).content[0].text).toBe("gamma");
		expect((out[out.length - 1] as any).content[0].text).toBe("delta");

		// 20 sequential turns of 8KB each -> total serialized history under 5K tokens (<20,000 chars)
		const seq20: AgentMessage[] = [];
		for (let i = 0; i < 20; i++) {
			const id = `s_${i}`;
			const isRead = i % 3 !== 2;
			if (isRead) seq20.push(makeReadAssistantCall(id, `src/mod${i % 4}.ts`));
			else seq20.push(makeReadAssistantCall(id, `src/unused_${i}.ts`));
			seq20.push(makeToolResult(id, isRead ? "read" : "bash", big));
		}
		const compacted20 = microcompactMessages(seq20);
		// Measure actual LLM content (toolCall + toolResult content, excluding internal usage/cost metadata)
		const compactedContentChars = compacted20.reduce(
			(sum, m) => sum + JSON.stringify((m as { content?: unknown }).content ?? "").length,
			0,
		);
		expect(Math.round(compactedContentChars / 4)).toBeLessThan(5_000);
	});

	test("stripAnsiAndCompactLines strips terminal escape codes and collapses blank lines", () => {
		const raw = "\x1b[32mPASS\x1b[0m\r\n\r\n\r\n\r\n\x1b[1mDone\x1b[0m";
		expect(stripAnsiAndCompactLines(raw)).toBe("PASS\n\nDone");

		const content = [{ type: "text", text: raw }];
		const res = pruneToolResultContent(content, { stripAnsi: true });
		expect(content[0].text).toBe("PASS\n\nDone");
		expect(res.removedChars).toBeGreaterThan(0);
	});
});
