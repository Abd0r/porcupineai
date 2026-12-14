/**
 * AgentSession - Core abstraction for agent lifecycle and session management.
 *
 * This class is shared between all run modes (interactive, print, rpc).
 * It encapsulates:
 * - Agent state access
 * - Event subscription with automatic session persistence
 * - Model and thinking level management
 * - Compaction (manual and auto)
 * - Bash execution
 * - Session switching and branching
 *
 * Modes use this class and add their own I/O layer on top.
 */

import { createHash } from "node:crypto";
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import { basename, dirname, join } from "node:path";
import type {
	Agent,
	AgentEvent,
	AgentMessage,
	AgentState,
	AgentTool,
	PrepareNextTurnContext,
	SubagentProgressEvent,
	SubagentResult,
	ThinkingLevel,
	UnknownToolResolution,
} from "@porcupineai/agent-core";
import { type AudioContent, contentText } from "@porcupineai/ai";
import type {
	AssistantMessage,
	AuthResult,
	ImageContent,
	Model,
	ProviderHeaders,
	TextContent,
	Usage,
} from "@porcupineai/ai/compat";
import {
	clampThinkingLevel,
	cleanupSessionResources,
	getSupportedThinkingLevels,
	isContextOverflow,
	isRetryableAssistantError,
	modelsAreEqual,
	type RetryCallbacks,
	resetApiProviders,
	streamSimple,
} from "@porcupineai/ai/compat";
import { getAgentDir } from "../config.ts";
import { getThemeByName, theme } from "../modes/interactive/theme/theme.ts";
import {
	type AdaptiveConcreteLevel,
	clampAdaptiveToAvailable,
	classifyAdaptiveReasoning,
} from "../porcupine/adaptive-reasoning.ts";
import { guardBashCommand } from "../porcupine/auto-mode.ts";
import { GOAL_SESSION_ENTRY, type GoalRecord, isGoalRecord } from "../porcupine/goal-record.ts";
import { classifyLazyToolActivation, resolveLazyToolActivation } from "../porcupine/lazy-tool-activation.ts";
import { classifyPlanTurnTool } from "../porcupine/plan-fence.ts";
import { createRepeatToolGuard } from "../porcupine/repeat-tool-guard.ts";
import { persistSubagentSession } from "../porcupine/subagent-sessions.ts";
import { buildSurfaceContext, type ClientSurface } from "../porcupine/surface-context.ts";
import { createComposedToolDefinition, listToolPolicies } from "../porcupine/tool-policy.ts";
import { pruneToolResultContent } from "../porcupine/tool-result-pruner.ts";
import { stripFrontmatter } from "../utils/frontmatter.ts";
import { resolvePath } from "../utils/paths.ts";
import { sleep } from "../utils/sleep.ts";
import { formatNoApiKeyFoundMessage, formatNoModelSelectedMessage } from "./auth-guidance.ts";
import { type BashResult, executeBashWithOperations } from "./bash-executor.ts";
import {
	type CompactionResult,
	type CompactionSettings,
	calculateContextTokens,
	collectEntriesForBranchSummary,
	compact,
	estimateContextTokens,
	estimateTokens,
	generateBranchSummary,
	prepareCompaction,
	resolveCompactionKeepRecentTokens,
	resolveCompactionReserveTokens,
	shouldCompact,
} from "./compaction/index.ts";
import { DEFAULT_THINKING_LEVEL } from "./defaults.ts";
import { exportSessionToHtml, type ToolHtmlRenderer } from "./export-html/index.ts";
import { createToolHtmlRenderer } from "./export-html/tool-renderer.ts";
import {
	type ContextUsage,
	type ExtensionCommandContextActions,
	type ExtensionErrorListener,
	type ExtensionMode,
	ExtensionRunner,
	type ExtensionUIContext,
	type InputSource,
	type MessageEndEvent,
	type MessageStartEvent,
	type MessageUpdateEvent,
	type ReplacedSessionContext,
	type SessionBeforeCompactResult,
	type SessionBeforeTreeResult,
	type SessionStartEvent,
	type ShutdownHandler,
	type ToolDefinition,
	type ToolExecutionEndEvent,
	type ToolExecutionStartEvent,
	type ToolExecutionUpdateEvent,
	type ToolInfo,
	type TreePreparation,
	type TurnEndEvent,
	type TurnStartEvent,
	wrapRegisteredTools,
} from "./extensions/index.ts";
import { emitSessionShutdownEvent } from "./extensions/runner.ts";
import type { ToolDefinition as _McpToolDefinition } from "./extensions/types.ts";
import { McpManager, type McpToolRegistrar } from "./mcp/manager.ts";
import type { BashExecutionMessage, CustomMessage } from "./messages.ts";
import { ModelRegistry } from "./model-registry.ts";
import type { ModelRuntime } from "./model-runtime.ts";
import { expandPromptTemplate, type PromptTemplate } from "./prompt-templates.ts";
import type { ResourceExtensionPaths, ResourceLoader } from "./resource-loader.ts";
import { createSandboxedBashOperations } from "./sandbox/index.ts";
import type { BranchSummaryEntry, CompactionEntry, SessionEntry, SessionManager } from "./session-manager.ts";
import { CURRENT_SESSION_VERSION, getLatestCompactionEntry, type SessionHeader } from "./session-manager.ts";
import {
	type CostBreakdownLine,
	formatCostSummary,
	formatUsageTable,
	type SessionUsageMeta,
	SessionUsageTracker,
} from "./session-usage.ts";
import type { SettingsManager } from "./settings-manager.ts";
import type { SlashCommandInfo } from "./slash-commands.ts";
import { createSyntheticSourceInfo, type SourceInfo } from "./source-info.ts";
import { SubagentMessageBus } from "./subagent-messaging.ts";
import { formatAgentTag, SubagentNamePool } from "./subagent-names.ts";
import { type BuildSystemPromptOptions, buildSystemPrompt } from "./system-prompt.ts";
import { type BashCommandGuard, type BashOperations, createLocalBashOperations } from "./tools/bash.ts";
import { createAllToolDefinitions } from "./tools/index.ts";
import { createToolDefinitionFromAgentTool } from "./tools/tool-definition-wrapper.ts";
import { addUsageToTotals, createUsageTotals } from "./usage-totals.ts";

// ============================================================================
// Skill Block Parsing
// ============================================================================

/** Parsed skill block from a user message */
export interface ParsedSkillBlock {
	name: string;
	location: string;
	content: string;
	userMessage: string | undefined;
}

/**
 * Parse a skill block from message text.
 * Returns null if the text doesn't contain a skill block.
 */
export function parseSkillBlock(text: string): ParsedSkillBlock | null {
	const match = text.match(/^<skill name="([^"]+)" location="([^"]+)">\n([\s\S]*?)\n<\/skill>(?:\n\n([\s\S]+))?$/);
	if (!match) return null;
	return {
		name: match[1],
		location: match[2],
		content: match[3],
		userMessage: match[4]?.trim() || undefined,
	};
}

/** Session-specific events that extend the core AgentEvent */
export type AgentSessionEvent =
	| Exclude<AgentEvent, { type: "agent_end" }>
	| {
			type: "agent_end";
			messages: AgentMessage[];
			willRetry: boolean;
	  }
	| { type: "agent_settled" }
	| { type: "goal_changed"; goal?: GoalRecord }
	| { type: "surface_changed"; surface: ClientSurface }
	| {
			type: "queue_update";
			steering: readonly string[];
			followUp: readonly string[];
	  }
	| { type: "compaction_start"; reason: "manual" | "threshold" | "overflow" }
	| { type: "entry_appended"; entry: SessionEntry }
	| { type: "session_info_changed"; name: string | undefined }
	| { type: "thinking_level_changed"; level: ThinkingLevel }
	| {
			type: "compaction_end";
			reason: "manual" | "threshold" | "overflow";
			result: CompactionResult | undefined;
			aborted: boolean;
			willRetry: boolean;
			errorMessage?: string;
	  }
	| { type: "auto_retry_start"; attempt: number; maxAttempts: number; delayMs: number; errorMessage: string }
	| { type: "auto_retry_end"; success: boolean; attempt: number; finalError?: string }
	| {
			type: "summarization_retry_scheduled";
			attempt: number;
			maxAttempts: number;
			delayMs: number;
			errorMessage: string;
	  }
	| { type: "summarization_retry_attempt_start"; source: "branchSummary" }
	| {
			type: "summarization_retry_attempt_start";
			source: "compaction";
			reason: "manual" | "threshold" | "overflow";
	  }
	| { type: "summarization_retry_finished" }
	| { type: "auto_retry_end"; success: boolean; attempt: number; finalError?: string }
	| { type: "bash_execution_update"; id?: string; delta: string };

/** Listener function for agent session events */
export type AgentSessionEventListener = (event: AgentSessionEvent) => void;

// ============================================================================
// Types
// ============================================================================

function withoutDeletedHeaders(headers: ProviderHeaders | undefined): Record<string, string> | undefined {
	return headers
		? Object.fromEntries(Object.entries(headers).filter((entry): entry is [string, string] => entry[1] !== null))
		: undefined;
}

export interface AgentSessionConfig {
	agent: Agent;
	sessionManager: SessionManager;
	settingsManager: SettingsManager;
	cwd: string;
	/** Active client surface. Serve mode sets "web"; interactive defaults to "tui". */
	clientSurface?: ClientSurface;
	/** Models to cycle through with Ctrl+P (from --models flag) */
	scopedModels?: Array<{ model: Model<any>; thinkingLevel?: ThinkingLevel }>;
	/** Resource loader for extensions, skills, prompts, themes, context files, and system prompt */
	resourceLoader: ResourceLoader;
	/** SDK custom tools registered outside extensions */
	customTools?: ToolDefinition[];
	/** Canonical model/auth runtime used by coding-agent internals. */
	modelRuntime: ModelRuntime;
	/** Initial active built-in tool names. Default: [read, bash, edit, write] */
	initialActiveToolNames?: string[];
	/** Optional allowlist of tool names. When provided, only these tool names are exposed. */
	allowedToolNames?: string[];
	/** Optional denylist of tool names. When provided, these tool names are not exposed. */
	excludedToolNames?: string[];
	/**
	 * Override base tools (useful for custom runtimes).
	 *
	 * These are synthesized into minimal ToolDefinitions internally so AgentSession can keep
	 * a definition-first registry even when callers provide plain AgentTool instances.
	 */
	baseToolsOverride?: Record<string, AgentTool>;
	/** Mutable ref used by Agent to access the current ExtensionRunner */
	extensionRunnerRef?: { current?: ExtensionRunner };
	/** Session start event metadata emitted when extensions bind to this runtime. */
	sessionStartEvent?: SessionStartEvent;
	/** Interactive confirm callback for user-gated tools (bash mutations, file writes in Ask mode). */
	confirmCallback?: (title: string, message: string) => Promise<boolean>;
}

export interface ExtensionBindings {
	uiContext?: ExtensionUIContext;
	mode?: ExtensionMode;
	commandContextActions?: ExtensionCommandContextActions;
	abortHandler?: () => void;
	shutdownHandler?: ShutdownHandler;
	onError?: ExtensionErrorListener;
}

/** Options for AgentSession.prompt() */
export interface PromptOptions {
	/** Whether to expand file-based prompt templates (default: true) */
	expandPromptTemplates?: boolean;
	/** Image attachments */
	images?: ImageContent[];
	/** Native-audio attachments (only when the active model declares audio input). */
	audio?: AudioContent[];
	/** When streaming, how to queue the message: "steer" (interrupt) or "followUp" (wait). Required if streaming. */
	streamingBehavior?: "steer" | "followUp";
	/** Source of input for extension input event handlers. Defaults to "interactive". */
	source?: InputSource;
	/** Internal hook used by RPC mode to observe prompt preflight acceptance or rejection. */
	preflightResult?: (success: boolean) => void;
}

/** Result from cycleModel() */
export interface ModelCycleResult {
	model: Model<any>;
	thinkingLevel: ThinkingLevel;
	/** Whether cycling through scoped models (--models flag) or all available */
	isScoped: boolean;
}

/** Session statistics for /session command */
export interface SessionStats {
	sessionFile: string | undefined;
	sessionId: string;
	userMessages: number;
	assistantMessages: number;
	toolCalls: number;
	toolResults: number;
	totalMessages: number;
	tokens: {
		input: number;
		output: number;
		cacheRead: number;
		cacheWrite: number;
		total: number;
	};
	cost: number;
	contextUsage?: ContextUsage;
}

interface ToolDefinitionEntry {
	definition: ToolDefinition;
	sourceInfo: SourceInfo;
}

function estimateMessagesTokens(messages: AgentMessage[]): number {
	let tokens = 0;
	for (const message of messages) {
		tokens += estimateTokens(message);
	}
	return tokens;
}

// ============================================================================
// Constants
// ============================================================================

/** Standard thinking levels */
const THINKING_LEVELS: ThinkingLevel[] = ["off", "minimal", "low", "medium", "high"];
const SESSION_POLICY_ENTRY = "porcupine.session-policy";
const POLICY_THINKING_LEVELS: readonly string[] = [...THINKING_LEVELS, "xhigh", "max"];

function isPolicyThinkingLevel(value: unknown): value is ThinkingLevel {
	return typeof value === "string" && POLICY_THINKING_LEVELS.includes(value);
}

interface SessionPolicy {
	version: 1;
	interactionMode: "ask" | "normal" | "auto";
	adaptive: boolean;
	adaptiveLastResolved?: ThinkingLevel;
}

function isSessionPolicy(value: unknown): value is SessionPolicy {
	if (!value || typeof value !== "object") return false;
	const data = value as Record<string, unknown>;
	return (
		data.version === 1 &&
		(data.interactionMode === "ask" || data.interactionMode === "normal" || data.interactionMode === "auto") &&
		typeof data.adaptive === "boolean" &&
		(data.adaptiveLastResolved === undefined || isPolicyThinkingLevel(data.adaptiveLastResolved))
	);
}

// ============================================================================
// AgentSession Class
// ============================================================================

/** Live per-slot view of one running sub-agent (WoT multi-panel). */
export interface SubagentRunInfo {
	id: string;
	/** Human tag name (without `@`); shown in status views and used for addressing. */
	name: string;
	/** First ~90 chars of the task — the "what it's working on" label. */
	task: string;
	status: "running" | "done" | "cancelled" | "failed";
	steps: number;
	lastTool?: string;
	/** Args of the last tool call, so the UI can render "Reading skill: X" etc. */
	lastToolArgs?: unknown;
	/** What the sub-agent is doing right now: a tool call, or thinking between turns. */
	phase?: "tool" | "thinking" | "compacting";
}

export class AgentSession {
	readonly agent: Agent;
	readonly sessionManager: SessionManager;
	readonly settingsManager: SettingsManager;

	private _scopedModels: Array<{ model: Model<any>; thinkingLevel?: ThinkingLevel }>;

	// Event subscription state
	private _unsubscribeAgent?: () => void;
	private _eventListeners: AgentSessionEventListener[] = [];
	private _isAgentRunActive = false;
	private _idleWaitPromise: Promise<void> | undefined;
	private _resolveIdleWait: (() => void) | undefined;

	/** Tracks pending steering messages for UI display. Removed when delivered. */
	private _steeringMessages: string[] = [];
	/** Tracks pending follow-up messages for UI display. Removed when delivered. */
	private _followUpMessages: string[] = [];
	/** Messages queued to be included with the next user prompt as context ("asides"). */
	private _pendingNextTurnMessages: CustomMessage[] = [];

	// Reasoning & interaction mode state (session-scoped, not yet persisted to JSONL).
	// /refresh snapshots and restores these so the session feels continuous after a full runtime rebuild.
	private _interactionMode: "ask" | "normal" | "auto";
	/** Inspection-only fence for built-in /plan draft turns. */
	private _planFenceActive = false;
	private _clientSurface: ClientSurface;

	// Sub-agent runtime state (concurrent up to subagent.maxConcurrent).
	private _activeSubagentRuns = 0;
	private readonly _subagentListeners = new Set<(event: SubagentProgressEvent) => void>();
	/** Per-run tracking (WoT-aware multi-slot panel). */
	private readonly _subagentRuns = new Map<string, SubagentRunInfo>();
	/** Cancel handles for running sub-agents (id -> abort). */
	private readonly _subagentCancellers = new Map<string, () => void>();
	/** WoT: live steer handles per sub-agent (instant context injection). */
	private readonly _subagentSteerers = new Map<string, (text: string) => void>();
	/** Web of Thoughts (WoT): shared peer-messaging bus for gated sub-agent conversations. */
	private readonly _subagentMessageBus = new SubagentMessageBus();
	/** Human tags for running sub-agents (@buck/@fudgy/@tinker by default). */
	private _subagentNamePool: SubagentNamePool | undefined;
	/** Short task excerpts per run id, used for spawn rosters and peer notices. */
	private readonly _subagentTaskExcerpts = new Map<string, string>();
	private _subagentNames(): SubagentNamePool {
		if (!this._subagentNamePool) {
			this._subagentNamePool = new SubagentNamePool(this.settingsManager.getSubagentSettings().names);
		}
		return this._subagentNamePool;
	}
	/** Display tag for a run id (`@buck`), falling back to a short id. */
	private _subagentTag(id: string): string {
		const name = this._subagentNamePool?.nameOf(id);
		return name ? formatAgentTag(name) : id.length > 10 ? id.slice(0, 10) : id;
	}
	/** Resolve a @tag, name, or raw id to a run id. */
	private _resolveSubagentRef(ref: string): string | undefined {
		return this._subagentNames().resolveRef(ref);
	}

	/** The WoT message bus (main agent + tests can inspect routed peer messages). */
	get subagentMessageBus(): SubagentMessageBus {
		return this._subagentMessageBus;
	}

	/**
	 * Main → sub (WoT): inject a message into a running sub-agent's LIVE context
	 * instantly (steered into its loop before the next response). Refuses to
	 * steer a settled sub-agent (its steerer may still be registered during the
	 * report-injection window — steering there would enqueue into an abandoned
	 * loop and record a message nobody acked).
	 */
	private _notifyPeersOfNewAgent(newId: string): void {
		const name = this._subagentNames().nameOf(newId);
		if (!name) return;
		const task = this._subagentTaskExcerpts.get(newId);
		const roster = this._subagentNames()
			.active()
			.map((entry) => entry.tag)
			.join(", ");
		const what = task ? ` (${task})` : "";
		const note = `[system] ${formatAgentTag(name)} is now active${what}. Active agents: @porcupine${roster ? `, ${roster}` : ""}.`;
		for (const [otherId, steer] of this._subagentSteerers) {
			if (otherId === newId) continue;
			try {
				steer(note);
			} catch {
				continue;
			}
			this._subagentMessageBus.recordMainToSub(otherId, note);
		}
	}

	sendMessageToSubagent(id: string, text: string): boolean {
		const resolved = this._resolveSubagentRef(id) ?? id;
		const run = this._subagentRuns.get(resolved);
		if (!run || run.status !== "running") return false;
		const steer = this._subagentSteerers.get(resolved);
		if (!steer) return false;
		steer(text);
		this._subagentMessageBus.recordMainToSub(resolved, text);
		return true;
	}

	/** Live per-slot view of running sub-agents (WoT-aware multi-panel). */
	get subagentState(): { runs: SubagentRunInfo[]; capacity: number } {
		const capacity = this.settingsManager.getSubagentSettings().maxConcurrent;
		return { runs: [...this._subagentRuns.values()], capacity };
	}

	/** True while any background sub-agent is still running. */
	hasActiveSubagents(): boolean {
		return this._activeSubagentRuns > 0;
	}

	/** Number of currently RUNNING sub-agents (done/failed runs excluded). */
	get runningSubagentCount(): number {
		let count = 0;
		for (const run of this._subagentRuns.values()) {
			if (run.status === "running") count += 1;
		}
		return count;
	}

	/** Remove settled (done/cancelled/failed) runs so the panel map stays bounded. */
	pruneSettledSubagentRuns(): void {
		for (const [id, run] of this._subagentRuns) {
			if (run.status !== "running") {
				this._subagentRuns.delete(id);
				this._subagentNames().release(id);
				this._subagentTaskExcerpts.delete(id);
			}
		}
	}

	/** Cancel one running sub-agent by tag or id. Returns false if it already settled. */
	cancelSubagent(id: string): boolean {
		const resolved = this._resolveSubagentRef(id) ?? id;
		const cancel = this._subagentCancellers.get(resolved);
		if (!cancel) return false;
		cancel();
		this._subagentCancellers.delete(resolved);
		return true;
	}

	/** Cancel all running background sub-agents (e.g. user Escape or session abort). Returns true if any were stopped. */
	cancelAllSubagents(): boolean {
		const hadAny = this._subagentCancellers.size > 0;
		for (const cancel of [...this._subagentCancellers.values()]) {
			cancel();
		}
		this._subagentCancellers.clear();
		return hadAny;
	}

	/** Subscribe to sub-agent progress events (TUI panel, Telegram presence). */
	onSubagentEvent(listener: (event: SubagentProgressEvent) => void): () => void {
		this._subagentListeners.add(listener);
		return () => this._subagentListeners.delete(listener);
	}

	private _emitSubagentEvent(event: SubagentProgressEvent): void {
		if (event.type === "start") {
			this._activeSubagentRuns += 1;
			// Prune settled runs so a fresh spawn never shares slots with ghosts.
			this.pruneSettledSubagentRuns();
			if (event.subagentId) {
				this._subagentRuns.set(event.subagentId, {
					id: event.subagentId,
					name: this._subagentNames().nameOf(event.subagentId) ?? this._subagentNames().claim(event.subagentId),
					task: event.task.slice(0, 90),
					status: "running",
					steps: 0,
				});
			}
		} else if (event.type === "step" && event.subagentId) {
			const run = this._subagentRuns.get(event.subagentId);
			if (run) {
				run.steps = event.step;
				run.lastTool = event.toolName;
				run.lastToolArgs = event.args;
				run.phase = "tool";
			}
		} else if (event.type === "turn" && event.subagentId) {
			const run = this._subagentRuns.get(event.subagentId);
			if (run) {
				run.steps = event.step;
				run.phase = "thinking";
			}
		} else if (event.type === "compacting" && event.subagentId) {
			const run = this._subagentRuns.get(event.subagentId);
			if (run) {
				run.steps = event.step;
				run.phase = "compacting";
			}
		} else if (event.type === "done") {
			this._activeSubagentRuns = Math.max(0, this._activeSubagentRuns - 1);
			if (event.subagentId) {
				const run = this._subagentRuns.get(event.subagentId);
				if (run) {
					run.status = event.result.ok ? "done" : event.result.cancelled ? "cancelled" : "failed";
					run.steps = event.result.steps;
				}
				this._subagentNames().release(event.subagentId);
				this._subagentTaskExcerpts.delete(event.subagentId);
			}
		}
		for (const listener of [...this._subagentListeners]) {
			try {
				listener(event);
			} catch (error) {
				// TUI listeners must never break the agent turn — but a swallowed
				// exception would silently kill UI updates (e.g. the sub-agent chip),
				// so record it where it can be diagnosed.
				try {
					appendFileSync(
						join(homedir(), ".porcupine", "agent", "ui-listener-errors.log"),
						`${new Date().toISOString()} event=${event.type} listeners=${this._subagentListeners.size} error=${
							error instanceof Error ? error.message : String(error)
						}\n`,
					);
				} catch {
					// logging must never throw either
				}
			}
		}
	}

	/**
	 * Background sub-agent finished: inject its report into the conversation as a
	 * next-turn custom message so it renders in the TUI and is in the main
	 * agent's context for its next step.
	 */
	/**
	 * WoT sub→main: inject a sub-agent message into the MAIN agent's context
	 * instantly — steered into the running turn, or a fresh turn when idle —
	 * exactly like report injection. The message is then marked delivered so the
	 * report fold-in never duplicates it.
	 */
	private async _injectSubagentMessage(message: import("./subagent-messaging.ts").PeerMessage): Promise<void> {
		try {
			// Mark delivered BEFORE the await: the report fold-in drains the main
			// inbox concurrently and would otherwise double-deliver this message.
			this._subagentMessageBus.markDeliveredToMain(message.id);
			await this.sendCustomMessage(
				{
					customType: "subagent_message",
					content: [{ type: "text", text: `📨 Sub-agent ${this._subagentTag(message.from)}: ${message.text}` }],
					display: true,
					details: { from: message.from, to: message.to },
				},
				// Same instant-delivery semantics as report injection.
				this.isIdle ? { triggerTurn: true } : { deliverAs: "steer" },
			);
		} catch {
			// Session disposed — the message stays in the main inbox for the report fold-in.
		}
	}

	private async _injectSubagentReport(id: string, result: SubagentResult): Promise<void> {
		// Persist the sub-agent run as a recallable sub-agent session file
		// (best-effort; it never throws). Runs with no transcript are skipped.
		// Await so a run is durable before the report fold-in returns (the exit
		// flush covers only the synchronous session buffer, not this path).
		await this._persistSubagentRun(id, result);
		try {
			const status = result.ok
				? "✓ done"
				: result.cancelled
					? "⏹ cancelled"
					: result.budgetExhausted
						? "⏹ budget exhausted"
						: "✗ failed";
			const text = [
				`⚙️ Sub-agent ${this._subagentTag(id)} ${status} after ${result.steps} step(s) (~${result.usage.contextTokens.toLocaleString()} ctx).`,
				"",
				result.summary.trim(),
			];
			if (result.error && !result.ok) text.push("", `Error: ${result.error}`);
			// WoT: fold any messages this sub-agent sent to the main agent into its
			// report so the parent sees them without a separate delivery mechanism.
			const toMain = this._subagentMessageBus.drainMainInbox().filter((message) => message.from === id);
			if (toMain.length > 0) {
				text.push("", "📨 Messages to you from this sub-agent:", ...toMain.map((m) => `- ${m.text}`));
			}
			await this.sendCustomMessage(
				{
					customType: "subagent_report",
					content: [{ type: "text", text: text.join("\n") }],
					display: true,
					details: { id, ok: result.ok, steps: result.steps, budgetExhausted: result.budgetExhausted },
				},
				// Deliver the report instantly, never gated on the next user turn:
				// - mid-turn: steer it into the running agent loop, which polls the
				//   steering queue and injects it before the next assistant step
				// - idle: append to history + emit now, then start a fresh turn so
				//   the main agent processes the report without waiting for a prompt.
				// isIdle (not isStreaming) so two concurrent completions can't both
				// triggerTurn — the second sees the first's active run and steers.
				this.isIdle ? { triggerTurn: true } : { deliverAs: "steer" },
			);
		} catch {
			// The session may have been disposed (restart); the report is best-effort.
		}
	}

	/**
	 * Persist a completed sub-agent run (ok, budget-exhausted, cancelled, or
	 * failed) as a recallable sub-agent session file. Best-effort: failures are
	 * swallowed so they never affect the running session.
	 */
	private async _persistSubagentRun(id: string, result: SubagentResult): Promise<void> {
		try {
			await persistSubagentSession({
				cwd: this._cwd,
				sessionDir: this.sessionManager.getSessionDir(),
				parentSessionId: this.sessionManager.getSessionId(),
				subagentId: id,
				task: result.summary || "(sub-agent run)",
				result: {
					messages: result.messages ?? [],
					ok: result.ok,
					steps: result.steps,
					budgetExhausted: result.budgetExhausted ?? false,
					cancelled: result.cancelled,
					summary: result.summary,
					usage: result.usage,
					error: result.error,
				},
			});
		} catch {
			// Best-effort persistence; never break the main session.
		}
	}

	private _resolveSubagentModel(spec: string | undefined): Model<any> | undefined {
		if (spec?.includes("/")) {
			const [provider, modelId] = spec.split("/");
			const resolved = provider && modelId ? this._modelRuntime.getModel(provider, modelId) : undefined;
			if (resolved) return resolved;
		}
		// Fallback: the parent's current model.
		return this.model;
	}
	private _adaptiveReasoning = false;
	private _adaptiveLastResolved: ThinkingLevel | undefined = undefined;

	// Compaction state
	private _compactionAbortController: AbortController | undefined = undefined;
	private _autoCompactionAbortController: AbortController | undefined = undefined;
	private _overflowRecoveryAttempted = false;

	// Branch summarization state
	private _branchSummaryAbortController: AbortController | undefined = undefined;

	// Retry state
	private _retryAbortController: AbortController | undefined = undefined;
	private _retryAttempt = 0;

	// Bash execution state
	private readonly _bashAbortControllers = new Set<AbortController>();
	private _pendingBashMessages: BashExecutionMessage[] = [];

	// Extension system
	private _extensionRunner!: ExtensionRunner;
	private _turnIndex = 0;

	private _resourceLoader: ResourceLoader;
	private _customTools: ToolDefinition[];
	private _baseCustomTools: ToolDefinition[];
	private _baseToolDefinitions: Map<string, ToolDefinition> = new Map();
	private _cwd: string;
	private _confirmCallback?: (title: string, message: string) => Promise<boolean>;
	private _extensionRunnerRef?: { current?: ExtensionRunner };
	private _initialActiveToolNames?: string[];
	private _allowedToolNames?: Set<string>;

	// MCP (Model Context Protocol) v1 client state.
	private _mcpManager?: import("./mcp/manager.ts").McpManager;
	private _mcpServerTools: Map<string, import("./extensions/types.ts").ToolDefinition[]> = new Map();
	private _excludedToolNames?: Set<string>;
	private _baseToolsOverride?: Record<string, AgentTool>;
	private _sessionStartEvent: SessionStartEvent;
	private _extensionUIContext?: ExtensionUIContext;
	private _extensionMode: ExtensionMode = "print";
	private _extensionCommandContextActions?: ExtensionCommandContextActions;
	private _extensionAbortHandler?: () => void;
	private _extensionShutdownHandler?: ShutdownHandler;
	private _extensionErrorListener?: ExtensionErrorListener;
	private _extensionErrorUnsubscriber?: () => void;

	private _modelRuntime: ModelRuntime;

	// Tool registry for extension getTools/setTools
	private _toolRegistry: Map<string, AgentTool> = new Map();
	private _toolDefinitions: Map<string, ToolDefinitionEntry> = new Map();
	private _toolPromptSnippets: Map<string, string> = new Map();
	private _toolPromptGuidelines: Map<string, string[]> = new Map();

	// Base system prompt (without extension appends) - used to apply fresh appends each turn
	private _baseSystemPrompt = "";
	private _baseSystemPromptOptions!: BuildSystemPromptOptions;
	private _systemPromptOverride?: string;
	/** Hash of the last system_prompt entry logged to the session (dedupe). */
	private _lastLoggedPromptHash = "";
	/**
	 * Full skills catalog in the system prompt. After context compaction we drop it
	 * to a short stub so the catalog does not re-inflate the window.
	 */
	private _includeSkillsCatalog = true;

	/**
	 * Consecutive-identical-tool-call loop breaker (dsh repeat-tool-reminder).
	 * Observes every tool call; at [3,5,8] identical calls it steers an advisory
	 * into the model's next step. Never vetoes or rewrites.
	 */
	private readonly _repeatToolGuard = createRepeatToolGuard({ exclude: ["todo_write"] });

	constructor(config: AgentSessionConfig) {
		this.agent = config.agent;
		this.sessionManager = config.sessionManager;
		this.settingsManager = config.settingsManager;
		this._interactionMode = this.settingsManager.getDefaultInteractionMode();
		this._clientSurface = config.clientSurface ?? "tui";
		this._scopedModels = config.scopedModels ?? [];
		this._resourceLoader = config.resourceLoader;
		this._customTools = config.customTools ?? [];
		this._baseCustomTools = config.customTools ?? [];
		this._cwd = config.cwd;
		this._modelRuntime = config.modelRuntime;
		this._extensionRunnerRef = config.extensionRunnerRef;
		this._confirmCallback = config.confirmCallback;
		this._initialActiveToolNames = config.initialActiveToolNames;
		this._allowedToolNames = config.allowedToolNames ? new Set(config.allowedToolNames) : undefined;
		this._excludedToolNames = config.excludedToolNames ? new Set(config.excludedToolNames) : undefined;
		this._baseToolsOverride = config.baseToolsOverride;
		this._sessionStartEvent = config.sessionStartEvent ?? { type: "session_start", reason: "startup" };
		this._restoreSessionPolicy();

		// WoT live-delivery hooks: sub→sub steers into the peer's context instantly
		// when the peer has a live steerer; sub→main injects into the main context
		// immediately (same steer/triggerTurn machinery as report injection).
		this._subagentMessageBus.setHooks({
			onDeliver: (message) => {
				const steer = this._subagentSteerers.get(message.to);
				if (!steer) return false;
				steer(message.text);
				return true;
			},
			onMainMessage: (message) => {
				void this._injectSubagentMessage(message);
			},
		});

		// Always subscribe to agent events for internal handling
		// (session persistence, extensions, auto-compaction, retry logic)
		this._unsubscribeAgent = this.agent.subscribe(this._handleAgentEvent);
		this._installAgentToolHooks();
		this.agent.resolveUnknownTool = (toolName, _context, signal) => this.resolveUnknownToolForLoop(toolName, signal);
		this._installAgentNextTurnRefresh();

		// Resumed sessions that already compacted should not re-inject the full catalog.
		this._includeSkillsCatalog = getLatestCompactionEntry(this.sessionManager.getBranch()) === undefined;

		this._buildRuntime({
			activeToolNames: this._initialActiveToolNames,
			includeAllExtensionTools: true,
		});

		// MCP: start enabled servers once the session exists (project-scoped
		// servers only start when the project is trusted). This is fire-and-forget;
		// tool registration flows through _refreshToolRegistry() via the registrar.
		void this.startMcp();
		// Composed tool policies (tools.porcupine.json) register even with zero
		// MCP servers configured.
		this._syncMcpTools();

		// Traceability: record the assembled prompt (model-visible == logged).
		this._recordSystemPromptIfChanged("session-start");
		this._persistSessionPolicy(false);
	}

	get modelRuntime(): ModelRuntime {
		return this._modelRuntime;
	}

	// ============================================================================
	// MCP (Model Context Protocol) — v1 wiring. Separated from other session logic
	// so the main agent can reason about MCP independently. Tools flow through the
	// _customTools/_refreshToolRegistry() path (same surface extensions use).
	// ============================================================================

	/** The active McpManager, or undefined before startMcp() runs. */
	get mcpManager(): McpManager | undefined {
		return this._mcpManager;
	}

	private _ensureMcpManager(): McpManager {
		if (this._mcpManager) return this._mcpManager;
		const registrar: McpToolRegistrar = {
			setServerTools: (serverKey, defs) => {
				this._mcpServerTools.set(serverKey, defs);
			},
			removeServer: (serverKey) => {
				this._mcpServerTools.delete(serverKey);
			},
			refresh: () => {
				this._syncMcpTools();
			},
		};
		this._mcpManager = new McpManager({
			cwd: this._cwd,
			agentDir: getAgentDir(),
			getMode: () => this._interactionMode,
			isProjectTrusted: () => this.settingsManager.isProjectTrusted(),
			confirm: this._confirmCallback,
			modelRuntime: this._modelRuntime,
			getModel: () => this.model,
			registrar,
		});
		return this._mcpManager;
	}

	private _syncMcpTools(): void {
		// Rebuild _customTools = original custom tools + MCP tools + composed tool
		// policies, then refresh the registry so all of them surface like any
		// extension/SDK tool.
		const mcpTools: _McpToolDefinition[] = [];
		for (const defs of this._mcpServerTools.values()) {
			mcpTools.push(...defs);
		}
		const policyTools = listToolPolicies(getAgentDir()).map((policy) => createComposedToolDefinition(policy));
		this._customTools = [...this._baseCustomTools, ...mcpTools, ...policyTools];
		// includeAllExtensionTools so MCP/policy tools are added as active.
		this._refreshToolRegistry({ includeAllExtensionTools: true });
	}

	/** Re-scan tools.porcupine.json and refresh the registry (after a refiner edit). */
	reloadToolPolicies(): void {
		this._syncMcpTools();
	}

	/**
	 * Start MCP servers. Global servers always start (still fail-closed at the
	 * tool level); project-scoped servers require project trust. Safe to call
	 * more than once; reloads instead of double-starting when already running.
	 */
	async startMcp(): Promise<void> {
		try {
			const manager = this._ensureMcpManager();
			await manager.loadAndStart();
		} catch (error) {
			this._extensionRunner?.emitError?.({
				extensionPath: "<mcp>",
				event: "session_start",
				error: error instanceof Error ? error.message : String(error),
			});
		}
	}

	/** Stop all MCP servers. Called on session shutdown/quit/reload. */
	async stopMcp(): Promise<void> {
		if (!this._mcpManager) return;
		try {
			await this._mcpManager.stopAll();
			this._mcpServerTools.clear();
			this._syncMcpTools();
		} catch {
			// best-effort teardown
		}
	}

	/** Re-read MCP config and reconnect changed servers (e.g. /mcp reload). */
	async reloadMcp(): Promise<void> {
		const manager = this._ensureMcpManager();
		await manager.reload();
	}

	private async _getRequiredRequestAuth(model: Model<any>): Promise<{
		apiKey?: string;
		headers?: Record<string, string>;
		env?: Record<string, string>;
	}> {
		let result: AuthResult | undefined;
		try {
			result = await this._modelRuntime.getAuth(model);
		} catch (error) {
			const cause = error instanceof Error ? error.cause : undefined;
			if (cause instanceof Error && cause.message === "authHeader requires a resolved API key") {
				throw new Error(formatNoApiKeyFoundMessage(model.provider));
			}
			throw error;
		}
		if (result && (result.auth.apiKey || result.auth.headers)) {
			return {
				apiKey: result.auth.apiKey,
				headers: withoutDeletedHeaders(result.auth.headers),
				env: result.env,
			};
		}

		const isOAuth = this._modelRuntime.isUsingOAuth(model.provider);
		if (isOAuth) {
			throw new Error(
				`Authentication failed for "${model.provider}". ` +
					`Credentials may have expired or network is unavailable. ` +
					`Run '/login ${model.provider}' to re-authenticate.`,
			);
		}
		throw new Error(formatNoApiKeyFoundMessage(model.provider));
	}

	private async _getSummarizationRequestAuth(model: Model<any>): Promise<{
		apiKey?: string;
		headers?: Record<string, string>;
		env?: Record<string, string>;
	}> {
		if (this.agent.streamFunction === streamSimple) {
			return this._getRequiredRequestAuth(model);
		}

		try {
			const result = await this._modelRuntime.getAuth(model);
			return result
				? { apiKey: result.auth.apiKey, headers: withoutDeletedHeaders(result.auth.headers), env: result.env }
				: {};
		} catch {
			return {};
		}
	}

	/**
	 * Install tool hooks once on the Agent instance.
	 *
	 * The callbacks read `this._extensionRunner` at execution time, so extension reload swaps in the
	 * new runner without reinstalling hooks. Extension-specific tool wrappers are still used to adapt
	 * registered tool execution to the extension context. Tool call and tool result interception now
	 * happens here instead of in wrappers.
	 */
	private _installAgentToolHooks(): void {
		this.agent.beforeToolCall = async ({ toolCall, args }) => {
			if (this._planFenceActive) {
				const verdict = classifyPlanTurnTool(toolCall.name, args);
				if (!verdict.allow) {
					return { block: true, reason: verdict.reason };
				}
			}
			const runner = this._extensionRunner;
			if (!runner.hasHandlers("tool_call")) {
				return undefined;
			}

			try {
				return await runner.emitToolCall({
					type: "tool_call",
					toolName: toolCall.name,
					toolCallId: toolCall.id,
					input: args as Record<string, unknown>,
				});
			} catch (err) {
				if (err instanceof Error) {
					throw err;
				}
				throw new Error(`Extension failed, blocking execution: ${String(err)}`);
			}
		};

		this.agent.afterToolCall = async ({ toolCall, args, result, isError }) => {
			const runner = this._extensionRunner;
			if (!runner.hasHandlers("tool_result")) {
				return undefined;
			}

			const hookResult = await runner.emitToolResult({
				type: "tool_result",
				toolName: toolCall.name,
				toolCallId: toolCall.id,
				input: args as Record<string, unknown>,
				content: result.content as (TextContent | ImageContent | AudioContent)[],
				details: result.details,
				isError,
				usage: result.usage,
			});

			if (!hookResult) {
				return undefined;
			}

			return {
				content: hookResult.content,
				details: hookResult.details,
				isError: hookResult.isError ?? isError,
				usage: hookResult.usage,
			};
		};
	}

	private _installAgentNextTurnRefresh(): void {
		const previousPrepareNextTurnWithContext =
			this.agent.prepareNextTurnWithContext ??
			(this.agent.prepareNextTurn
				? async (_turn: PrepareNextTurnContext, signal?: AbortSignal) => await this.agent.prepareNextTurn?.(signal)
				: undefined);
		this.agent.prepareNextTurnWithContext = async (turn, signal) => {
			const previousSnapshot = await previousPrepareNextTurnWithContext?.(turn, signal);
			const previousContext = previousSnapshot?.context ?? turn.context;
			const systemPrompt = this._systemPromptOverride ?? this._baseSystemPrompt;
			const nextModel = this.agent.state.model;
			const nextThinkingLevel = this.agent.state.thinkingLevel;

			// Traceability: the exact dispatch envelope is logged per step, and the
			// assembled prompt is snapshotted whenever it changes (model-visible ==
			// logged, the dsh invariant). Never throws: logging must not break a step.
			try {
				this._recordSystemPromptIfChanged("step");
				this.sessionManager.appendRequestHeader({
					model: nextModel?.id ?? "unknown",
					provider: (nextModel as { provider?: string } | undefined)?.provider,
					thinkingLevel: nextThinkingLevel ?? "off",
					promptHash: createHash("sha1").update(systemPrompt).digest("hex"),
					toolNames: this.agent.state.tools.map((t) => t.name),
				});
			} catch {
				// Best-effort: a persistence failure must not block the model request.
			}

			return {
				...previousSnapshot,
				context: {
					...previousContext,
					systemPrompt,
					tools: this.agent.state.tools.slice(),
				},
				model: nextModel,
				thinkingLevel: nextThinkingLevel,
			};
		};
	}

	// =========================================================================
	// Event Subscription
	// =========================================================================

	/** Emit an event to all listeners */
	private _emit(event: AgentSessionEvent): void {
		for (const l of this._eventListeners) {
			l(event);
		}
	}

	private _emitQueueUpdate(): void {
		this._emit({
			type: "queue_update",
			steering: [...this._steeringMessages],
			followUp: [...this._followUpMessages],
		});
	}

	private _getIdleWaitPromise(): Promise<void> {
		if (!this._idleWaitPromise) {
			this._idleWaitPromise = new Promise((resolve) => {
				this._resolveIdleWait = resolve;
			});
		}
		return this._idleWaitPromise;
	}

	private _resolveIdleWaitIfIdle(): void {
		if (this._isAgentRunActive || !this._resolveIdleWait) {
			return;
		}
		const resolve = this._resolveIdleWait;
		this._idleWaitPromise = undefined;
		this._resolveIdleWait = undefined;
		resolve();
	}

	private async _emitAgentSettled(): Promise<void> {
		this._isAgentRunActive = false;
		try {
			await this._extensionRunner.emit({ type: "agent_settled" });
			this._emit({ type: "agent_settled" });
		} finally {
			this._resolveIdleWaitIfIdle();
		}
	}

	// Track last assistant message for auto-compaction check
	private _lastAssistantMessage: AssistantMessage | undefined = undefined;

	// Live per-turn usage accumulator for /usage and /cost. In-memory per session;
	// rebuilt from persisted entries on demand so it never goes stale across turns.
	private _sessionUsage = new SessionUsageTracker();

	/** Internal handler for agent events - shared by subscribe and reconnect */
	private _handleAgentEvent = async (event: AgentEvent): Promise<void> => {
		// When a user message starts, check if it's from either queue and remove it BEFORE emitting
		// This ensures the UI sees the updated queue state
		if (event.type === "message_start" && event.message.role === "user") {
			this._overflowRecoveryAttempted = false;
			const messageText = contentText(event.message.content, "");
			if (messageText) {
				// Check steering queue first
				const steeringIndex = this._steeringMessages.indexOf(messageText);
				if (steeringIndex !== -1) {
					this._steeringMessages.splice(steeringIndex, 1);
					this._emitQueueUpdate();
				} else {
					// Check follow-up queue
					const followUpIndex = this._followUpMessages.indexOf(messageText);
					if (followUpIndex !== -1) {
						this._followUpMessages.splice(followUpIndex, 1);
						this._emitQueueUpdate();
					}
				}
			}
		}

		// Emit to extensions first
		await this._emitExtensionEvent(event);

		// Loop breaker: observe identical consecutive tool calls and steer an
		// advisory (hidden custom message) before the next step when a threshold
		// fires. Best-effort: the agent loop must never break because of it.
		if (event.type === "tool_execution_start") {
			try {
				const advisory = this._repeatToolGuard.observe(event.toolName, event.args);
				if (advisory) {
					this.agent.steer({
						role: "custom",
						customType: "repeat_tool_reminder",
						content: [{ type: "text", text: advisory }],
						display: false,
						timestamp: Date.now(),
					});
				}
			} catch {
				// Advisories never break the session.
			}
		}

		// Notify all listeners
		this._emit(event.type === "agent_end" ? { ...event, willRetry: this._willRetryAfterAgentEnd(event) } : event);

		// Handle session persistence
		if (event.type === "message_end") {
			// Check if this is a custom message from extensions
			if (event.message.role === "custom") {
				// Persist as CustomMessageEntry
				this.sessionManager.appendCustomMessageEntry(
					event.message.customType,
					event.message.content,
					event.message.display,
					event.message.details,
				);
			} else if (
				event.message.role === "user" ||
				event.message.role === "assistant" ||
				event.message.role === "toolResult"
			) {
				// Tool-result hygiene (dsh tool-result-pruner): oversized text in a
				// tool result is cut to a bounded head/marker/tail before it enters
				// the session and the next model request. In-place, deterministic,
				// and never marks the result as an error.
				if (event.message.role === "toolResult" && Array.isArray(event.message.content)) {
					pruneToolResultContent(event.message.content, {
						stripAnsi: event.message.toolName === "bash",
					});
				}
				// Regular LLM message - persist as SessionMessageEntry
				this.sessionManager.appendMessage(event.message);
			}
			// Other message types (bashExecution, compactionSummary, branchSummary) are persisted elsewhere

			// Record per-turn usage into the in-memory tracker for /usage and /cost.
			if (event.message.role === "assistant") {
				const assistantMsg = event.message as AssistantMessage;
				const meta: SessionUsageMeta = {
					provider: assistantMsg.provider,
					model: assistantMsg.model,
					responseModel: assistantMsg.responseModel,
				};
				this._sessionUsage.record(assistantMsg.usage, meta);
			} else if (event.message.role === "toolResult" && event.message.usage) {
				this._sessionUsage.record(event.message.usage);
			}

			// Track assistant message for auto-compaction (checked on agent_end)
			if (event.message.role === "assistant") {
				this._lastAssistantMessage = event.message;

				const assistantMsg = event.message as AssistantMessage;
				if (assistantMsg.stopReason !== "error") {
					this._overflowRecoveryAttempted = false;
				}

				// Reset retry counter immediately on successful assistant response
				// This prevents accumulation across multiple LLM calls within a turn
				if (assistantMsg.stopReason !== "error" && this._retryAttempt > 0) {
					this._emit({
						type: "auto_retry_end",
						success: true,
						attempt: this._retryAttempt,
					});
					this._retryAttempt = 0;
				}
			}
		}
	};

	private _willRetryAfterAgentEnd(event: Extract<AgentEvent, { type: "agent_end" }>): boolean {
		const settings = this.settingsManager.getRetrySettings();
		if (!settings.enabled || this._retryAttempt >= settings.maxRetries) {
			return false;
		}

		for (let i = event.messages.length - 1; i >= 0; i--) {
			const message = event.messages[i];
			if (message.role === "assistant") {
				return this._isRetryableError(message as AssistantMessage);
			}
		}
		return false;
	}

	/** Find the last assistant message in agent state (including aborted ones) */
	private _findLastAssistantMessage(): AssistantMessage | undefined {
		const messages = this.agent.state.messages;
		for (let i = messages.length - 1; i >= 0; i--) {
			const msg = messages[i];
			if (msg.role === "assistant") {
				return msg as AssistantMessage;
			}
		}
		return undefined;
	}

	private _replaceMessageInPlace(target: AgentMessage, replacement: AgentMessage): void {
		// Agent-core stores the finalized message object in its state before emitting message_end.
		// SessionManager persistence happens later in _handleAgentEvent() with event.message.
		// Mutating this object in place keeps agent state, later turn/agent events, listeners,
		// and the eventual SessionManager.appendMessage(event.message) persistence in sync.
		if (target === replacement) {
			return;
		}

		const targetRecord = target as unknown as Record<string, unknown>;
		for (const key of Object.keys(targetRecord)) {
			delete targetRecord[key];
		}
		Object.assign(targetRecord, replacement);
	}

	/** Emit extension events based on agent events */
	private async _emitExtensionEvent(event: AgentEvent): Promise<void> {
		if (event.type === "agent_start") {
			this._turnIndex = 0;
			await this._extensionRunner.emit({ type: "agent_start" });
		} else if (event.type === "agent_end") {
			await this._extensionRunner.emit({ type: "agent_end", messages: event.messages });
		} else if (event.type === "turn_start") {
			const extensionEvent: TurnStartEvent = {
				type: "turn_start",
				turnIndex: this._turnIndex,
				timestamp: Date.now(),
			};
			await this._extensionRunner.emit(extensionEvent);
		} else if (event.type === "turn_end") {
			const extensionEvent: TurnEndEvent = {
				type: "turn_end",
				turnIndex: this._turnIndex,
				message: event.message,
				toolResults: event.toolResults,
			};
			await this._extensionRunner.emit(extensionEvent);
			this._turnIndex++;
		} else if (event.type === "message_start") {
			const extensionEvent: MessageStartEvent = {
				type: "message_start",
				message: event.message,
			};
			await this._extensionRunner.emit(extensionEvent);
		} else if (event.type === "message_update") {
			const extensionEvent: MessageUpdateEvent = {
				type: "message_update",
				message: event.message,
				assistantMessageEvent: event.assistantMessageEvent,
			};
			await this._extensionRunner.emit(extensionEvent);
		} else if (event.type === "message_end") {
			const extensionEvent: MessageEndEvent = {
				type: "message_end",
				message: event.message,
			};
			const replacement = await this._extensionRunner.emitMessageEnd(extensionEvent);
			if (replacement) {
				// Untyped extension handlers can return messages with null/missing content;
				// normalize so it never enters agent state or session history.
				const normalized =
					(replacement.role === "user" ||
						replacement.role === "assistant" ||
						replacement.role === "toolResult" ||
						replacement.role === "custom") &&
					replacement.content == null
						? ({ ...replacement, content: [] } as AgentMessage)
						: replacement;
				this._replaceMessageInPlace(event.message, normalized);
			}
		} else if (event.type === "tool_execution_start") {
			const extensionEvent: ToolExecutionStartEvent = {
				type: "tool_execution_start",
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				args: event.args,
			};
			await this._extensionRunner.emit(extensionEvent);
		} else if (event.type === "tool_execution_update") {
			const extensionEvent: ToolExecutionUpdateEvent = {
				type: "tool_execution_update",
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				args: event.args,
				partialResult: event.partialResult,
			};
			await this._extensionRunner.emit(extensionEvent);
		} else if (event.type === "tool_execution_end") {
			const extensionEvent: ToolExecutionEndEvent = {
				type: "tool_execution_end",
				toolCallId: event.toolCallId,
				toolName: event.toolName,
				result: event.result,
				isError: event.isError,
			};
			await this._extensionRunner.emit(extensionEvent);
		}
	}

	/**
	 * Subscribe to agent events.
	 * Session persistence is handled internally (saves messages on message_end).
	 * Multiple listeners can be added. Returns unsubscribe function for this listener.
	 */
	subscribe(listener: AgentSessionEventListener): () => void {
		this._eventListeners.push(listener);

		// Return unsubscribe function for this specific listener
		return () => {
			const index = this._eventListeners.indexOf(listener);
			if (index !== -1) {
				this._eventListeners.splice(index, 1);
			}
		};
	}

	/**
	 * Temporarily disconnect from agent events.
	 * User listeners are preserved and will receive events again after resubscribe().
	 * Used internally during operations that need to pause event processing.
	 */
	private _disconnectFromAgent(): void {
		if (this._unsubscribeAgent) {
			this._unsubscribeAgent();
			this._unsubscribeAgent = undefined;
		}
	}

	/**
	 * Reconnect to agent events after _disconnectFromAgent().
	 * Preserves all existing listeners.
	 */
	private _reconnectToAgent(): void {
		if (this._unsubscribeAgent) return; // Already connected
		this._unsubscribeAgent = this.agent.subscribe(this._handleAgentEvent);
	}

	/**
	 * Remove all listeners and disconnect from agent.
	 * Call this when completely done with the session.
	 */
	dispose(): void {
		try {
			this.abortRetry();
			this.abortCompaction();
			this.abortBranchSummary();
			this.abortBash();
			this.agent.abort();
			// Session teardown also stops any background sub-agents.
			this.cancelAllSubagents();
			// MCP: stop stdio servers on session shutdown (best-effort async teardown).
			void this.stopMcp();
		} catch {
			// Dispose must succeed even if an abort hook throws.
		}

		this._extensionRunner.invalidate(
			"This extension ctx is stale after session replacement or reload. Do not use a captured porcupine or command ctx after ctx.newSession(), ctx.fork(), ctx.switchSession(), or ctx.reload(). For newSession, fork, and switchSession, move post-replacement work into withSession and use the ctx passed to withSession. For reload, do not use the old ctx after await ctx.reload().",
		);
		this._disconnectFromAgent();
		this._eventListeners = [];
		cleanupSessionResources(this.sessionId);
	}

	// =========================================================================
	// Read-only State Access
	// =========================================================================

	/** Full agent state */
	get state(): AgentState {
		return this.agent.state;
	}

	/** Current model (may be undefined if not yet selected) */
	get model(): Model<any> | undefined {
		return this.agent.state.model;
	}

	/** Current thinking level */
	get thinkingLevel(): ThinkingLevel {
		return this.agent.state.thinkingLevel;
	}

	/** Whether the session is currently processing an agent run or post-run continuation. */
	get isStreaming(): boolean {
		return this._isAgentRunActive;
	}

	/** Whether the session has no active agent run, retry, auto-compaction, or queued continuation. */
	get isIdle(): boolean {
		return !this._isAgentRunActive;
	}

	/** Current effective system prompt (includes any per-turn extension modifications) */
	get systemPrompt(): string {
		return this.agent.state.systemPrompt;
	}

	/** Current retry attempt (0 if not retrying) */
	get retryAttempt(): number {
		return this._retryAttempt;
	}

	/**
	 * Get the names of currently active tools.
	 * Returns the names of tools currently set on the agent.
	 */
	getActiveToolNames(): string[] {
		return this.agent.state.tools.map((t) => t.name);
	}

	/**
	 * Get all configured tools with name, description, parameter schema, prompt guidelines, and source metadata.
	 */
	getAllTools(): ToolInfo[] {
		return Array.from(this._toolDefinitions.values()).map(({ definition, sourceInfo }) => ({
			name: definition.name,
			description: definition.description,
			parameters: definition.parameters,
			promptGuidelines: definition.promptGuidelines,
			sourceInfo,
		}));
	}

	getToolDefinition(name: string): ToolDefinition | undefined {
		return this._toolDefinitions.get(name)?.definition;
	}

	/**
	 * Set active tools by name.
	 * Only tools in the registry can be enabled. Unknown tool names are ignored.
	 * Also rebuilds the system prompt to reflect the new tool set.
	 * Changes take effect on the next agent turn.
	 */
	setActiveToolsByName(toolNames: string[]): void {
		const tools: AgentTool[] = [];
		const validToolNames: string[] = [];
		for (const name of toolNames) {
			const tool = this._toolRegistry.get(name);
			if (tool) {
				tools.push(tool);
				validToolNames.push(name);
			}
		}
		this.agent.state.tools = tools;

		// Rebuild base system prompt with new tool set
		this._baseSystemPrompt = this._rebuildSystemPrompt(validToolNames);
		this.agent.state.systemPrompt = this._systemPromptOverride ?? this._baseSystemPrompt;
		this._recordSystemPromptIfChanged("tools");
	}

	/** Whether compaction or branch summarization is currently running */
	get isCompacting(): boolean {
		return (
			this._autoCompactionAbortController !== undefined ||
			this._compactionAbortController !== undefined ||
			this._branchSummaryAbortController !== undefined
		);
	}

	/** All messages including custom types like BashExecutionMessage */
	get messages(): AgentMessage[] {
		return this.agent.state.messages;
	}

	/** Current steering mode */
	get steeringMode(): "all" | "one-at-a-time" {
		return this.agent.steeringMode;
	}

	/** Current follow-up mode */
	get followUpMode(): "all" | "one-at-a-time" {
		return this.agent.followUpMode;
	}

	/** Current session file path, or undefined if sessions are disabled */
	get sessionFile(): string | undefined {
		return this.sessionManager.getSessionFile();
	}

	/** Current session ID */
	get sessionId(): string {
		return this.sessionManager.getSessionId();
	}

	/** Current session display name, if set */
	get sessionName(): string | undefined {
		return this.sessionManager.getSessionName();
	}

	/** Scoped models for cycling (from --models flag) */
	get scopedModels(): ReadonlyArray<{ model: Model<any>; thinkingLevel?: ThinkingLevel }> {
		return this._scopedModels;
	}

	/** Update scoped models for cycling */
	setScopedModels(scopedModels: Array<{ model: Model<any>; thinkingLevel?: ThinkingLevel }>): void {
		this._scopedModels = scopedModels;
	}

	/** File-based prompt templates */
	get promptTemplates(): ReadonlyArray<PromptTemplate> {
		return this._resourceLoader.getPrompts().prompts;
	}

	private _normalizePromptSnippet(text: string | undefined): string | undefined {
		if (!text) return undefined;
		const oneLine = text
			.replace(/[\r\n]+/g, " ")
			.replace(/\s+/g, " ")
			.trim();
		return oneLine.length > 0 ? oneLine : undefined;
	}

	private _normalizePromptGuidelines(guidelines: string[] | undefined): string[] {
		if (!guidelines || guidelines.length === 0) {
			return [];
		}

		const unique = new Set<string>();
		for (const guideline of guidelines) {
			const normalized = guideline.trim();
			if (normalized.length > 0) {
				unique.add(normalized);
			}
		}
		return Array.from(unique);
	}

	private _rebuildSystemPrompt(toolNames: string[]): string {
		const validToolNames = toolNames.filter((name) => this._toolRegistry.has(name));
		const toolSnippets: Record<string, string> = {};
		const promptGuidelines: string[] = [];
		for (const name of validToolNames) {
			const snippet = this._toolPromptSnippets.get(name);
			if (snippet) {
				toolSnippets[name] = snippet;
			}

			const toolGuidelines = this._toolPromptGuidelines.get(name);
			if (toolGuidelines) {
				promptGuidelines.push(...toolGuidelines);
			}
		}

		const loaderSystemPrompt = this._resourceLoader.getSystemPrompt();
		const loaderAppendSystemPrompt = this._resourceLoader.getAppendSystemPrompt();
		const window = this.model?.contextWindow ?? 0;
		const reserve =
			this.settingsManager.getCompactionSettings().reserveTokens ?? (window > 0 ? Math.round(window * 0.2) : 0);
		const appendParts = [
			...loaderAppendSystemPrompt,
			buildSurfaceContext(this._clientSurface, {
				maxSubagents: this.settingsManager.getSubagentSettings().maxConcurrent,
				...(window > 0 && reserve > 0
					? { compactAtPercent: Math.max(1, Math.min(99, Math.round(((window - reserve) / window) * 100))) }
					: {}),
			}),
		];
		const appendSystemPrompt = appendParts.join("\n\n");
		const loadedSkills = this._resourceLoader.getSkills().skills;
		const loadedContextFiles = this._resourceLoader.getAgentsFiles().agentsFiles;
		// Auto Mode is derived from the canonical interaction mode: `/auto` and
		// `/modes auto` are the same state, so the prompt, bash gate, and footer
		// can never disagree.
		const autoMode = this._interactionMode === "auto";

		this._baseSystemPromptOptions = {
			cwd: this._cwd,
			skills: loadedSkills,
			includeSkillsCatalog: this._includeSkillsCatalog,
			contextFiles: loadedContextFiles,
			customPrompt: loaderSystemPrompt,
			appendSystemPrompt,
			selectedTools: validToolNames,
			toolSnippets,
			promptGuidelines,
			autoMode,
			// Benchmark pin (dsh minimal preset): PORCUPINE_BENCHMARK=1 replaces
			// the whole prompt with a fixed persona so runs are byte-stable.
			minimalPrompt: process.env.PORCUPINE_BENCHMARK === "1",
		};
		return buildSystemPrompt(this._baseSystemPromptOptions);
	}

	/** Drop full skills catalog from the system prompt after a successful compaction. */
	private _applyPostCompactionSystemPrompt(): void {
		if (!this._includeSkillsCatalog) {
			// Already on the stub; still rebuild so prompt matches current tools/context.
		}
		this._includeSkillsCatalog = false;
		this._baseSystemPrompt = this._rebuildSystemPrompt(this.getActiveToolNames());
		if (!this._systemPromptOverride) {
			this.agent.state.systemPrompt = this._baseSystemPrompt;
		}
		this._recordSystemPromptIfChanged("compaction");
	}

	/**
	 * Log the effective system prompt as a durable system_prompt entry, but only
	 * when its sha1 changed since the last logged snapshot (model-visible ==
	 * logged; the dsh request-header invariant). Never throws.
	 */
	private _recordSystemPromptIfChanged(reason: string): void {
		try {
			const prompt = this._systemPromptOverride ?? this._baseSystemPrompt;
			if (!prompt) return;
			const hash = createHash("sha1").update(prompt).digest("hex");
			if (hash === this._lastLoggedPromptHash) return;
			this._lastLoggedPromptHash = hash;
			this.sessionManager.appendSystemPrompt(prompt, hash, reason);
		} catch {
			// Best-effort traceability; logging must never break the session.
		}
	}

	// =========================================================================
	// Prompting
	// =========================================================================

	private async _runAgentPrompt(messages: AgentMessage | AgentMessage[]): Promise<void> {
		this._isAgentRunActive = true;
		try {
			await this.agent.prompt(messages);
			while (await this._handlePostAgentRun()) {
				await this.agent.continue();
			}
		} finally {
			this._systemPromptOverride = undefined;
			this._flushPendingBashMessages();
			await this._emitAgentSettled();
		}
	}

	private async _handlePostAgentRun(): Promise<boolean> {
		const msg = this._lastAssistantMessage;
		this._lastAssistantMessage = undefined;
		if (!msg) {
			return false;
		}

		if (this._isRetryableError(msg) && (await this._prepareRetry(msg))) {
			return true;
		}

		if (msg.stopReason === "error" && this._retryAttempt > 0) {
			this._emit({
				type: "auto_retry_end",
				success: false,
				attempt: this._retryAttempt,
				finalError: msg.errorMessage,
			});
			this._retryAttempt = 0;
		}

		if (await this._checkCompaction(msg)) {
			return true;
		}

		// The agent loop drains both queues before emitting agent_end. Any messages
		// here were queued by agent_end extension handlers and need a continuation.
		return this.agent.hasQueuedMessages();
	}

	/**
	 * Send a prompt to the agent.
	 * - Handles extension commands (registered via porcupine.registerCommand) immediately, even during streaming
	 * - Expands file-based prompt templates by default
	 * - During streaming, queues via steer() or followUp() based on streamingBehavior option
	 * - Validates model and API key before sending (when not streaming)
	 * @throws Error if streaming and no streamingBehavior specified
	 * @throws Error if no model selected or no API key available (when not streaming)
	 */
	async prompt(text: string, options?: PromptOptions): Promise<void> {
		const expandPromptTemplates = options?.expandPromptTemplates ?? true;
		const preflightResult = options?.preflightResult;
		let messages: AgentMessage[] | undefined;

		try {
			// Handle extension commands first (execute immediately, even during streaming)
			// Extension commands manage their own LLM interaction via porcupine.sendMessage()
			if (expandPromptTemplates && text.startsWith("/")) {
				const handled = await this._tryExecuteExtensionCommand(text);
				if (handled) {
					// Extension command executed, no prompt to send
					preflightResult?.(true);
					return;
				}
			}

			// Emit input event for extension interception (before skill/template expansion)
			let currentText = text;
			let currentImages = options?.images;
			const currentAudio = options?.audio;
			if (this._extensionRunner.hasHandlers("input")) {
				const inputResult = await this._extensionRunner.emitInput(
					currentText,
					currentImages,
					options?.source ?? "interactive",
					this.isStreaming ? options?.streamingBehavior : undefined,
				);
				if (inputResult.action === "handled") {
					preflightResult?.(true);
					return;
				}
				if (inputResult.action === "transform") {
					currentText = inputResult.text;
					currentImages = inputResult.images ?? currentImages;
				}
			}

			// Expand skill commands (/skill:name args) and prompt templates (/template args)
			let expandedText = currentText;
			if (expandPromptTemplates) {
				expandedText = this._expandSkillCommand(expandedText);
				expandedText = expandPromptTemplate(expandedText, [...this.promptTemplates]);
			}

			// Date/time lives in the system prompt (session start) and compaction only —
			// not on every user turn (was polluting chat + history).

			// If streaming, queue via steer() or followUp() based on option
			if (this.isStreaming) {
				if (!options?.streamingBehavior) {
					throw new Error(
						"Agent is already processing. Specify streamingBehavior ('steer' or 'followUp') to queue the message.",
					);
				}
				if (options.streamingBehavior === "followUp") {
					await this._queueFollowUp(expandedText, currentImages);
				} else {
					await this._queueSteer(expandedText, currentImages);
				}
				preflightResult?.(true);
				return;
			}

			// Flush any pending bash messages before the new prompt
			this._flushPendingBashMessages();

			// Validate model
			if (!this.model) {
				throw new Error(formatNoModelSelectedMessage());
			}

			const hasConfiguredAuth =
				this._modelRuntime.hasConfiguredAuth(this.model.provider) ||
				(await this._modelRuntime.checkAuth(this.model.provider)) !== undefined;
			if (!hasConfiguredAuth) {
				const isOAuth = this._modelRuntime.isUsingOAuth(this.model.provider);
				if (isOAuth) {
					throw new Error(
						`Authentication failed for "${this.model.provider}". ` +
							`Credentials may have expired or network is unavailable. ` +
							`Run '/login ${this.model.provider}' to re-authenticate.`,
					);
				}
				throw new Error(formatNoApiKeyFoundMessage(this.model.provider));
			}

			// Check if we need to compact before sending (catches aborted responses).
			// The user's new prompt is sent below, so do not call agent.continue() here.
			const lastAssistant = this._findLastAssistantMessage();
			if (lastAssistant) {
				await this._checkCompaction(lastAssistant, false);
			}

			// Adaptive reasoning: classify thinking effort for THIS user message only.
			// Feeds the resolved level into the runtime before the turn starts.
			if (this._adaptiveReasoning && this.model) {
				const resolved: AdaptiveConcreteLevel = await classifyAdaptiveReasoning({
					userMessage: expandedText,
					modelRuntime: this._modelRuntime,
					model: this.model,
				});
				const clamped = clampAdaptiveToAvailable(resolved, this.getAvailableThinkingLevels());
				this._adaptiveLastResolved = clamped;
				if (this.agent.state.thinkingLevel !== clamped) {
					this.agent.state.thinkingLevel = clamped;
					this.sessionManager.appendThinkingLevelChange(clamped);
					this._emit({ type: "thinking_level_changed", level: clamped });
				}
				this._persistSessionPolicy(false);
			}

			// Build messages array (custom message if any, then user message)
			messages = [];

			// Add user message
			const userContent: (TextContent | ImageContent | AudioContent)[] = [{ type: "text", text: expandedText }];
			if (currentImages) {
				userContent.push(...currentImages);
			}
			if (currentAudio) {
				userContent.push(...currentAudio);
			}
			messages.push({
				role: "user",
				content: userContent,
				timestamp: Date.now(),
			});

			// Inject any pending "nextTurn" messages as context alongside the user message
			for (const msg of this._pendingNextTurnMessages) {
				messages.push(msg);
			}
			this._pendingNextTurnMessages = [];

			// Emit before_agent_start extension event
			const result = await this._extensionRunner.emitBeforeAgentStart(
				expandedText,
				currentImages,
				this._baseSystemPrompt,
				this._baseSystemPromptOptions,
			);
			// If an extension returned a prompt override (e.g. image-scraper OCR),
			// patch the first user message in place so the main model never sees
			// raw image bytes.
			if (result?.prompt !== undefined) {
				const firstUser = messages.find((m) => m.role === "user");
				if (firstUser && Array.isArray(firstUser.content)) {
					firstUser.content = [{ type: "text", text: result.prompt }];
				}
			}
			// Add all custom messages from extensions
			if (result?.messages) {
				for (const msg of result.messages) {
					messages.push({
						role: "custom",
						customType: msg.customType,
						// Untyped extensions can pass null/missing content; normalize at ingestion.
						content: msg.content ?? [],
						display: msg.display,
						details: msg.details,
						timestamp: Date.now(),
					});
				}
			}
			// Apply extension-modified system prompt, or reset to base
			if (result?.systemPrompt !== undefined) {
				this._systemPromptOverride = result.systemPrompt;
				this.agent.state.systemPrompt = result.systemPrompt;
			} else {
				// Ensure we're using the base prompt (in case previous turn had modifications)
				this._systemPromptOverride = undefined;
				this.agent.state.systemPrompt = this._baseSystemPrompt;
			}
			this._recordSystemPromptIfChanged("override");
		} catch (error) {
			preflightResult?.(false);
			throw error;
		}

		if (!messages) {
			return;
		}

		preflightResult?.(true);
		await this._runAgentPrompt(messages);
	}

	/**
	 * Try to execute an extension command. Returns true if command was found and executed.
	 */
	private async _tryExecuteExtensionCommand(text: string): Promise<boolean> {
		// Parse command name and args
		const spaceIndex = text.indexOf(" ");
		const commandName = spaceIndex === -1 ? text.slice(1) : text.slice(1, spaceIndex);
		const args = spaceIndex === -1 ? "" : text.slice(spaceIndex + 1);

		const command = this._extensionRunner.getCommand(commandName);
		if (!command) return false;

		// Get command context from extension runner (includes session control methods)
		const ctx = this._extensionRunner.createCommandContext();

		try {
			await command.handler(args, ctx);
			return true;
		} catch (err) {
			// Emit error via extension runner
			this._extensionRunner.emitError({
				extensionPath: `command:${commandName}`,
				event: "command",
				error: err instanceof Error ? err.message : String(err),
			});
			return true;
		}
	}

	/**
	 * Expand skill commands (/skill:name args) to their full content.
	 * Returns the expanded text, or the original text if not a skill command or skill not found.
	 * Emits errors via extension runner if file read fails.
	 */

	private _expandSkillCommand(text: string): string {
		if (!text.startsWith("/skill:")) return text;

		const spaceIndex = text.indexOf(" ");
		const skillName = spaceIndex === -1 ? text.slice(7) : text.slice(7, spaceIndex);
		const args = spaceIndex === -1 ? "" : text.slice(spaceIndex + 1).trim();

		const skill = this.resourceLoader.getSkills().skills.find((s) => s.name === skillName);
		if (!skill) return text; // Unknown skill, pass through

		try {
			const content = readFileSync(skill.filePath, "utf-8");
			const body = stripFrontmatter(content).trim();
			const skillBlock = `<skill name="${skill.name}" location="${skill.filePath}">\nReferences are relative to ${skill.baseDir}.\n\n${body}\n</skill>`;
			return args ? `${skillBlock}\n\n${args}` : skillBlock;
		} catch (err) {
			// Emit error like extension commands do
			this._extensionRunner.emitError({
				extensionPath: skill.filePath,
				event: "skill_expansion",
				error: err instanceof Error ? err.message : String(err),
			});
			return text; // Return original on error
		}
	}

	/**
	 * Queue a steering message while the agent is running.
	 * Delivered after the current assistant turn finishes executing its tool calls,
	 * before the next LLM call.
	 * Expands skill commands and prompt templates. Errors on extension commands.
	 * @param images Optional image attachments to include with the message
	 * @throws Error if text is an extension command
	 */
	async steer(text: string, images?: ImageContent[]): Promise<void> {
		// Check for extension commands (cannot be queued)
		if (text.startsWith("/")) {
			this._throwIfExtensionCommand(text);
		}

		// Expand skill commands and prompt templates
		let expandedText = this._expandSkillCommand(text);
		expandedText = expandPromptTemplate(expandedText, [...this.promptTemplates]);

		await this._queueSteer(expandedText, images);
	}

	/**
	 * Queue a follow-up message to be processed after the agent finishes.
	 * Delivered only when agent has no more tool calls or steering messages.
	 * Expands skill commands and prompt templates. Errors on extension commands.
	 * @param images Optional image attachments to include with the message
	 * @throws Error if text is an extension command
	 */
	async followUp(text: string, images?: ImageContent[]): Promise<void> {
		// Check for extension commands (cannot be queued)
		if (text.startsWith("/")) {
			this._throwIfExtensionCommand(text);
		}

		// Expand skill commands and prompt templates
		let expandedText = this._expandSkillCommand(text);
		expandedText = expandPromptTemplate(expandedText, [...this.promptTemplates]);

		await this._queueFollowUp(expandedText, images);
	}

	/**
	 * Internal: Queue a steering message (already expanded, no extension command check).
	 */
	private async _queueSteer(text: string, images?: ImageContent[]): Promise<void> {
		this._steeringMessages.push(text);
		this._emitQueueUpdate();
		const content: (TextContent | ImageContent | AudioContent)[] = [{ type: "text", text }];
		if (images) {
			content.push(...images);
		}
		this.agent.steer({
			role: "user",
			content,
			timestamp: Date.now(),
		});
	}

	/**
	 * Internal: Queue a follow-up message (already expanded, no extension command check).
	 */
	private async _queueFollowUp(text: string, images?: ImageContent[]): Promise<void> {
		this._followUpMessages.push(text);
		this._emitQueueUpdate();
		const content: (TextContent | ImageContent | AudioContent)[] = [{ type: "text", text }];
		if (images) {
			content.push(...images);
		}
		this.agent.followUp({
			role: "user",
			content,
			timestamp: Date.now(),
		});
	}

	/**
	 * Throw an error if the text is an extension command.
	 */
	private _throwIfExtensionCommand(text: string): void {
		const spaceIndex = text.indexOf(" ");
		const commandName = spaceIndex === -1 ? text.slice(1) : text.slice(1, spaceIndex);
		const command = this._extensionRunner.getCommand(commandName);

		if (command) {
			throw new Error(
				`Extension command "/${commandName}" cannot be queued. Use prompt() or execute the command when not streaming.`,
			);
		}
	}

	/**
	 * Send a custom message to the session. Creates a CustomMessageEntry.
	 *
	 * Handles three cases:
	 * - Streaming: queues message, processed when loop pulls from queue
	 * - Not streaming + triggerTurn: appends to state/session, starts new turn
	 * - Not streaming + no trigger: appends to state/session, no turn
	 *
	 * @param message Custom message with customType, content, display, details
	 * @param options.triggerTurn If true and not streaming, triggers a new LLM turn
	 * @param options.deliverAs Delivery mode: "steer", "followUp", or "nextTurn"
	 */
	async sendCustomMessage<T = unknown>(
		message: Pick<CustomMessage<T>, "customType" | "content" | "display" | "details">,
		options?: { triggerTurn?: boolean; deliverAs?: "steer" | "followUp" | "nextTurn" },
	): Promise<void> {
		const appMessage = {
			role: "custom" as const,
			customType: message.customType,
			// Untyped extensions can pass null/missing content; normalize at ingestion.
			content: message.content ?? [],
			display: message.display,
			details: message.details,
			timestamp: Date.now(),
		} satisfies CustomMessage<T>;
		if (options?.deliverAs === "nextTurn") {
			// Documented extension API (docs/extensions.md): defer delivery until the
			// next user prompt. Deliberately not used by built-in flows anymore —
			// the sub-agent report injects instantly via steer/triggerTurn instead.
			this._pendingNextTurnMessages.push(appMessage);
		} else if (this.isStreaming) {
			if (options?.deliverAs === "followUp") {
				this.agent.followUp(appMessage);
			} else {
				this.agent.steer(appMessage);
			}
		} else if (options?.triggerTurn) {
			await this._runAgentPrompt(appMessage);
		} else {
			this.agent.state.messages.push(appMessage);
			this.sessionManager.appendCustomMessageEntry(
				message.customType,
				message.content,
				message.display,
				message.details,
			);
			this._emit({ type: "message_start", message: appMessage });
			this._emit({ type: "message_end", message: appMessage });
		}
	}

	/**
	 * Send a user message to the agent. Always triggers a turn.
	 * When the agent is streaming, use deliverAs to specify how to queue the message.
	 *
	 * @param content User message content (string or content array)
	 * @param options.deliverAs Delivery mode when streaming: "steer" or "followUp"
	 */
	async sendUserMessage(
		content: string | (TextContent | ImageContent | AudioContent)[],
		options?: { deliverAs?: "steer" | "followUp" },
	): Promise<void> {
		// Normalize content to text string + optional images
		let text: string;
		let images: ImageContent[] | undefined;

		if (typeof content === "string") {
			text = content;
		} else {
			const textParts: string[] = [];
			images = [];
			for (const part of content) {
				if (part.type === "text") {
					textParts.push(part.text);
				} else if (part.type === "image") {
					images.push(part);
				}
				// audio blocks are not part of the images-based extraction
			}
			text = textParts.join("\n");
			if (images.length === 0) images = undefined;
		}

		// Use prompt() with expandPromptTemplates: false to skip command handling and template expansion
		await this.prompt(text, {
			expandPromptTemplates: false,
			streamingBehavior: options?.deliverAs,
			images,
			source: "extension",
		});
	}

	/**
	 * Clear all queued messages and return them.
	 * Useful for restoring to editor when user aborts.
	 * @returns Object with steering and followUp arrays
	 */
	clearQueue(): { steering: string[]; followUp: string[] } {
		const steering = [...this._steeringMessages];
		const followUp = [...this._followUpMessages];
		this._steeringMessages = [];
		this._followUpMessages = [];
		this.agent.clearAllQueues();
		this._emitQueueUpdate();
		return { steering, followUp };
	}

	/** Number of pending messages (includes both steering and follow-up) */
	get pendingMessageCount(): number {
		return this._steeringMessages.length + this._followUpMessages.length;
	}

	/** Get pending steering messages (read-only) */
	getSteeringMessages(): readonly string[] {
		return this._steeringMessages;
	}

	/** Get pending follow-up messages (read-only) */
	getFollowUpMessages(): readonly string[] {
		return this._followUpMessages;
	}

	/** Remove a still-pending steering prompt while retaining peer/custom messages and image blocks. */
	removeSteering(index: number, expected: string): boolean {
		if (!Number.isInteger(index) || index < 0 || this._steeringMessages[index] !== expected) return false;
		const queued = this.agent.drainSteeringMessages();
		const users = queued.filter((message) => message.role === "user");
		if (
			users.length !== this._steeringMessages.length ||
			users.some((message, position) => contentText(message.content, "") !== this._steeringMessages[position])
		) {
			for (const message of queued) this.agent.steer(message);
			return false;
		}
		for (const message of queued) if (message !== users[index]) this.agent.steer(message);
		this._steeringMessages.splice(index, 1);
		this._emitQueueUpdate();
		return true;
	}

	/** Remove a still-pending follow-up without dropping steering messages or images. */
	removeFollowUp(index: number, expected: string): boolean {
		if (!Number.isInteger(index) || index < 0 || this._followUpMessages[index] !== expected) return false;
		const queued = this.agent.drainFollowUpMessages();
		if (queued.length !== this._followUpMessages.length) {
			for (const message of queued) this.agent.followUp(message);
			return false;
		}
		queued.forEach((message, position) => {
			if (position !== index) this.agent.followUp(message);
		});
		this._followUpMessages.splice(index, 1);
		this._emitQueueUpdate();
		return true;
	}

	get resourceLoader(): ResourceLoader {
		return this._resourceLoader;
	}

	/**
	 * Abort current operation and wait for agent to become idle.
	 */
	async abort(): Promise<void> {
		this.abortRetry();
		this.agent.abort();
		// Escape / interrupt also stops background sub-agents.
		this.cancelAllSubagents();
		await this.waitForIdle();
	}

	async waitForIdle(): Promise<void> {
		if (this.isIdle) {
			return;
		}
		// Must wait for SESSION-level settlement (the extension `agent_settled`
		// emit included) — regression #6363 asserts this contract.
		await this._getIdleWaitPromise();
	}

	// =========================================================================
	// Model Management
	// =========================================================================

	private async _emitModelSelect(
		nextModel: Model<any>,
		previousModel: Model<any> | undefined,
		source: "set" | "cycle" | "restore",
	): Promise<void> {
		if (modelsAreEqual(previousModel, nextModel)) return;
		await this._extensionRunner.emit({
			type: "model_select",
			model: nextModel,
			previousModel,
			source,
		});
	}

	/**
	 * Set model directly.
	 * Validates that auth is configured, saves to session and settings.
	 * @throws Error if no auth is configured for the model
	 */
	async setModel(model: Model<any>): Promise<void> {
		if (!(await this._modelRuntime.checkAuth(model.provider))) {
			throw new Error(`No API key for ${model.provider}/${model.id}`);
		}

		const previousModel = this.model;
		const thinkingLevel = this._getThinkingLevelForModelSwitch();
		this.agent.state.model = model;
		this.sessionManager.appendModelChange(model.provider, model.id);
		this.settingsManager.setDefaultModelAndProvider(model.provider, model.id);

		// Re-clamp thinking level for new model's capabilities
		this.setThinkingLevel(thinkingLevel);

		await this._emitModelSelect(model, previousModel, "set");
	}

	/**
	 * Cycle to next/previous model.
	 * Uses scoped models (from --models flag) if available, otherwise all available models.
	 * @param direction - "forward" (default) or "backward"
	 * @returns The new model info, or undefined if only one model available
	 */
	async cycleModel(direction: "forward" | "backward" = "forward"): Promise<ModelCycleResult | undefined> {
		if (this._scopedModels.length > 0) {
			return this._cycleScopedModel(direction);
		}
		return this._cycleAvailableModel(direction);
	}

	private async _cycleScopedModel(direction: "forward" | "backward"): Promise<ModelCycleResult | undefined> {
		const checks = await Promise.all(
			this._scopedModels.map(async (scoped) => ({
				scoped,
				auth: await this._modelRuntime.checkAuth(scoped.model.provider),
			})),
		);
		const scopedModels = checks.filter(({ auth }) => auth !== undefined).map(({ scoped }) => scoped);
		if (scopedModels.length <= 1) return undefined;

		const currentModel = this.model;
		let currentIndex = scopedModels.findIndex((sm) => modelsAreEqual(sm.model, currentModel));

		if (currentIndex === -1) currentIndex = 0;
		const len = scopedModels.length;
		const nextIndex = direction === "forward" ? (currentIndex + 1) % len : (currentIndex - 1 + len) % len;
		const next = scopedModels[nextIndex];
		const thinkingLevel = this._getThinkingLevelForModelSwitch(next.thinkingLevel);

		// Apply model
		this.agent.state.model = next.model;
		this.sessionManager.appendModelChange(next.model.provider, next.model.id);
		this.settingsManager.setDefaultModelAndProvider(next.model.provider, next.model.id);

		// Apply thinking level.
		// - Explicit scoped model thinking level overrides current session level
		// - Undefined scoped model thinking level inherits the current session preference
		// setThinkingLevel clamps to model capabilities.
		this.setThinkingLevel(thinkingLevel);

		await this._emitModelSelect(next.model, currentModel, "cycle");

		return { model: next.model, thinkingLevel: this.thinkingLevel, isScoped: true };
	}

	private async _cycleAvailableModel(direction: "forward" | "backward"): Promise<ModelCycleResult | undefined> {
		const availableModels = await this._modelRuntime.getAvailable();
		if (availableModels.length <= 1) return undefined;

		const currentModel = this.model;
		let currentIndex = availableModels.findIndex((m) => modelsAreEqual(m, currentModel));

		if (currentIndex === -1) currentIndex = 0;
		const len = availableModels.length;
		const nextIndex = direction === "forward" ? (currentIndex + 1) % len : (currentIndex - 1 + len) % len;
		const nextModel = availableModels[nextIndex];

		const thinkingLevel = this._getThinkingLevelForModelSwitch();
		this.agent.state.model = nextModel;
		this.sessionManager.appendModelChange(nextModel.provider, nextModel.id);
		this.settingsManager.setDefaultModelAndProvider(nextModel.provider, nextModel.id);

		// Re-clamp thinking level for new model's capabilities
		this.setThinkingLevel(thinkingLevel);

		await this._emitModelSelect(nextModel, currentModel, "cycle");

		return { model: nextModel, thinkingLevel: this.thinkingLevel, isScoped: false };
	}

	// =========================================================================
	// Thinking Level Management
	// =========================================================================

	/**
	 * Set thinking level.
	 * Clamps to model capabilities based on available thinking levels.
	 * Saves to session and settings only if the level actually changes.
	 */
	setThinkingLevel(level: ThinkingLevel): void {
		const availableLevels = this.getAvailableThinkingLevels();
		const effectiveLevel = availableLevels.includes(level) ? level : this._clampThinkingLevel(level, availableLevels);

		// Only persist if actually changing
		const previousLevel = this.agent.state.thinkingLevel;
		const isChanging = effectiveLevel !== previousLevel;

		this.agent.state.thinkingLevel = effectiveLevel;

		if (isChanging) {
			this.sessionManager.appendThinkingLevelChange(effectiveLevel);
			if (this.supportsThinking() || effectiveLevel !== "off") {
				this.settingsManager.setDefaultThinkingLevel(effectiveLevel);
			}
			this._emit({ type: "thinking_level_changed", level: effectiveLevel });
			void this._extensionRunner.emit({
				type: "thinking_level_select",
				level: effectiveLevel,
				previousLevel,
			});
		}
	}

	/**
	 * Cycle to next thinking level.
	 * @returns New level, or undefined if model doesn't support thinking
	 */
	cycleThinkingLevel(): ThinkingLevel | "adaptive" | undefined {
		if (!this.supportsThinking()) return undefined;

		const modes = this.getAvailableReasoningModes();
		const currentMode = this.getReasoningMode();
		const currentIndex = modes.indexOf(currentMode);
		const nextIndex = (currentIndex + 1) % modes.length;
		const nextMode = modes[nextIndex];

		this.setReasoningMode(nextMode);
		return nextMode;
	}

	/**
	 * Get available thinking levels for current model.
	 * The provider will clamp to what the specific model supports internally.
	 */
	getAvailableThinkingLevels(): ThinkingLevel[] {
		if (!this.model) return THINKING_LEVELS;
		return getSupportedThinkingLevels(this.model) as ThinkingLevel[];
	}

	/**
	 * Check if current model supports thinking/reasoning.
	 */
	supportsThinking(): boolean {
		return !!this.model?.reasoning;
	}

	private _getThinkingLevelForModelSwitch(explicitLevel?: ThinkingLevel): ThinkingLevel {
		if (explicitLevel !== undefined) {
			return explicitLevel;
		}
		if (!this.supportsThinking()) {
			return this.settingsManager.getDefaultThinkingLevel() ?? DEFAULT_THINKING_LEVEL;
		}
		return this.thinkingLevel;
	}

	private _clampThinkingLevel(level: ThinkingLevel, _availableLevels: ThinkingLevel[]): ThinkingLevel {
		return this.model ? (clampThinkingLevel(this.model, level) as ThinkingLevel) : "off";
	}

	// =========================================================================
	// Queue Mode Management
	// =========================================================================

	private syncQueueModesFromSettings(): void {
		this.agent.steeringMode = this.settingsManager.getSteeringMode();
		this.agent.followUpMode = this.settingsManager.getFollowUpMode();
	}

	/**
	 * Set steering message mode.
	 * Saves to settings.
	 */
	setSteeringMode(mode: "all" | "one-at-a-time"): void {
		this.agent.steeringMode = mode;
		this.settingsManager.setSteeringMode(mode);
	}

	// =========================================================================
	// Interaction Mode Management
	// =========================================================================

	/** Current interaction mode (ask / normal / auto). */
	get interactionMode(): "ask" | "normal" | "auto" {
		return this._interactionMode;
	}

	/** Set the interaction mode for this session. */
	setInteractionMode(mode: "ask" | "normal" | "auto"): void {
		this._interactionMode = mode;
		this._persistSessionPolicy();
		this._refreshPolicyPrompt();
	}

	private _refreshPolicyPrompt(): void {
		this._baseSystemPrompt = this._rebuildSystemPrompt(this.getActiveToolNames());
		this.agent.state.systemPrompt = this._systemPromptOverride ?? this._baseSystemPrompt;
		this._recordSystemPromptIfChanged("policy");
	}

	/** Policy belongs to the active branch, never to global preferences or model context. */
	private _persistSessionPolicy(flush = true): void {
		const policy: SessionPolicy = {
			version: 1,
			interactionMode: this._interactionMode,
			adaptive: this._adaptiveReasoning,
			...(this._adaptiveLastResolved === undefined ? {} : { adaptiveLastResolved: this._adaptiveLastResolved }),
		};
		const latest = this.sessionManager
			.getBranch()
			.reverse()
			.find((entry) => entry.type === "custom" && entry.customType === SESSION_POLICY_ENTRY);
		if (latest?.type !== "custom" || JSON.stringify(latest.data) !== JSON.stringify(policy)) {
			this.sessionManager.appendCustomEntry(SESSION_POLICY_ENTRY, policy);
		}
		// The normal journal defers its first flush until an assistant responds.
		// A user choice must survive closing the client before that first response.
		if (flush) this.sessionManager.forceFlushToDisk();
	}

	private _restoreSessionPolicy(): void {
		this._interactionMode = this.settingsManager.getDefaultInteractionMode();
		this._adaptiveReasoning = false;
		this._adaptiveLastResolved = undefined;
		const latest = this.sessionManager
			.getBranch()
			.reverse()
			.find((entry) => entry.type === "custom" && entry.customType === SESSION_POLICY_ENTRY);
		if (latest?.type !== "custom") return;
		if (!isSessionPolicy(latest.data)) {
			// Corrupt/unknown records must not revive older Auto authority.
			this._interactionMode = "ask";
			return;
		}
		this._interactionMode = latest.data.interactionMode;
		this._adaptiveReasoning = latest.data.adaptive;
		if (this._adaptiveReasoning && latest.data.adaptiveLastResolved !== undefined) {
			this._adaptiveLastResolved = this._clampThinkingLevel(
				latest.data.adaptiveLastResolved,
				this.getAvailableThinkingLevels(),
			);
		}
	}

	/** Enable or disable the inspection-only plan-turn fence. */
	/** Which client is in front of the user. Drives the surface prompt block. */
	get clientSurface(): ClientSurface {
		return this._clientSurface;
	}

	/**
	 * Switch surfaces (a client attached, detached or took over) and rebuild the
	 * prompt. The agent is also told explicitly, because a turn already in flight
	 * keeps the prompt it started with.
	 */
	setClientSurface(surface: ClientSurface): void {
		if (surface === this._clientSurface) return;
		const previous = this._clientSurface;
		this._clientSurface = surface;
		this._baseSystemPrompt = this._rebuildSystemPrompt(this.getActiveToolNames());
		this.agent.state.systemPrompt = this._systemPromptOverride ?? this._baseSystemPrompt;
		this._recordSystemPromptIfChanged("surface");
		this._emit({ type: "surface_changed", surface });
		void this.sendCustomMessage(
			{
				customType: "porcupine.surface-switch",
				content: [
					`[Surface switch] ${previous} -> ${surface}.`,
					surface === "web"
						? "The browser workbench is now active: diagrams, charts and 3D scenes render there."
						: surface === "tui"
							? "The terminal client is now active: text only, no visuals."
							: "No client is attached: write output that survives being logged.",
					"Do not claim capabilities of the previous surface.",
				].join("\n"),
				display: false,
			},
			{ deliverAs: "nextTurn" },
		);
	}

	/** Whether the inspection-only plan fence is currently blocking mutating tools. */
	get planFenceActive(): boolean {
		return this._planFenceActive;
	}

	setPlanFenceActive(active: boolean): void {
		this._planFenceActive = active;
	}

	/**
	 * Lazy tool activation for the agent loop: seat a registered-but-inactive
	 * tool the moment the model tries to call it. Never throws; fail-closed
	 * to undefined (generic not-found) on any error.
	 */
	async resolveUnknownToolForLoop(toolName: string, signal?: AbortSignal): Promise<UnknownToolResolution | undefined> {
		try {
			return await resolveLazyToolActivation(
				toolName,
				{
					hasTool: (name) => this._toolDefinitions.has(name),
					isActive: (name) => this.agent.state.tools.some((tool) => tool.name === name),
					getTool: (name) => this._toolRegistry.get(name),
					seat: (name) => {
						this.setActiveToolsByName([...this.getActiveToolNames(), name]);
					},
					mode: this._interactionMode,
					confirm: this._confirmCallback,
					classify: () =>
						classifyLazyToolActivation({
							modelRuntime: this._modelRuntime,
							model: this.model,
							toolName,
						}),
				},
				signal,
			);
		} catch {
			return undefined;
		}
	}

	// =========================================================================
	// Auto Mode Management
	// =========================================================================

	/** Whether Auto Mode (fail-closed safety gate) is active for this session. */
	get isAutoModeEnabled(): boolean {
		return this._interactionMode === "auto";
	}

	/** `/auto on|off` — drives the canonical interaction mode so the gate follows. */
	setAutoMode(enabled: boolean): boolean {
		this.setInteractionMode(enabled ? "auto" : "normal");
		return this.isAutoModeEnabled;
	}

	/** Toggle Auto Mode and return the resulting state. */
	toggleAutoMode(): boolean {
		return this.setAutoMode(!this.isAutoModeEnabled);
	}

	/** Set the interactive confirm callback (Ask / flagged-Normal prompts). */
	setConfirmCallback(callback: ((title: string, message: string) => Promise<boolean>) | undefined): void {
		this._confirmCallback = callback;
	}

	// =========================================================================
	// Adaptive Reasoning Management
	// =========================================================================

	/** Whether adaptive reasoning (per-turn LLM classification) is active. */
	get isAdaptiveReasoningEnabled(): boolean {
		return this._adaptiveReasoning;
	}

	/**
	 * Last resolved adaptive thinking level (the concrete level the classifier
	 * picked for the most recent user message). Undefined until the first
	 * resolution.
	 */
	get adaptiveLastResolved(): ThinkingLevel | undefined {
		return this._adaptiveLastResolved;
	}

	/** Enable or disable adaptive reasoning. Returns the resulting state. */
	setAdaptiveReasoning(enabled: boolean): boolean {
		this._adaptiveReasoning = enabled;
		if (!enabled) this._adaptiveLastResolved = undefined;
		this._persistSessionPolicy();
		return enabled;
	}

	/** Toggle adaptive reasoning and return the resulting state. */
	toggleAdaptiveReasoning(): boolean {
		return this.setAdaptiveReasoning(!this._adaptiveReasoning);
	}

	// =========================================================================
	// Reasoning Mode (thinking level + adaptive)
	// =========================================================================

	/**
	 * Current reasoning mode: "adaptive" or the active concrete thinking level.
	 * When adaptive is enabled the effective level is resolved per-turn.
	 */
	getReasoningMode(): ThinkingLevel | "adaptive" {
		return this._adaptiveReasoning ? "adaptive" : this.thinkingLevel;
	}

	/**
	 * Apply a reasoning mode. "adaptive" enables adaptive reasoning; a concrete
	 * level disables adaptive and clamps the thinking level to model support.
	 * Returns the mode that was actually applied.
	 */
	setReasoningMode(mode: ThinkingLevel | "adaptive"): ThinkingLevel | "adaptive" {
		if (mode === "adaptive") {
			this.setAdaptiveReasoning(true);
			return "adaptive";
		}
		this._adaptiveReasoning = false;
		this._adaptiveLastResolved = undefined;
		this.setThinkingLevel(mode);
		this._persistSessionPolicy();
		return this.thinkingLevel;
	}

	/**
	 * Available reasoning modes for the current model: concrete thinking levels
	 * plus "adaptive".
	 */
	getAvailableReasoningModes(): Array<ThinkingLevel | "adaptive"> {
		return [...this.getAvailableThinkingLevels(), "adaptive"];
	}

	/**
	 * Snapshot live session policy for an in-process `/refresh` replacement.
	 */
	snapshotEphemeralSessionState(): {
		interactionMode: "ask" | "normal" | "auto";
		autoModeEnabled: boolean;
		reasoningMode: ThinkingLevel | "adaptive";
		thinkingLevel: ThinkingLevel;
		adaptiveLastResolved: ThinkingLevel | undefined;
	} {
		return {
			interactionMode: this._interactionMode,
			autoModeEnabled: this.isAutoModeEnabled,
			reasoningMode: this.getReasoningMode(),
			thinkingLevel: this.thinkingLevel,
			adaptiveLastResolved: this._adaptiveLastResolved,
		};
	}

	/** Restore {@link snapshotEphemeralSessionState} onto a fresh AgentSession after runtime rebuild. */
	restoreEphemeralSessionState(snapshot: {
		interactionMode: "ask" | "normal" | "auto";
		autoModeEnabled: boolean;
		reasoningMode: ThinkingLevel | "adaptive";
		thinkingLevel: ThinkingLevel;
		adaptiveLastResolved?: ThinkingLevel;
	}): void {
		// Assign silently — do not append thinking_level / settings writes just because we refreshed.
		// Legacy snapshots may carry autoModeEnabled=true alongside interactionMode="normal"
		// (the two used to be separate states); Auto wins — it was the intent.
		this._interactionMode =
			snapshot.autoModeEnabled || snapshot.interactionMode === "auto" ? "auto" : snapshot.interactionMode;
		if (snapshot.reasoningMode === "adaptive") {
			this._adaptiveReasoning = true;
			this._adaptiveLastResolved =
				snapshot.adaptiveLastResolved === undefined
					? undefined
					: this._clampThinkingLevel(snapshot.adaptiveLastResolved, this.getAvailableThinkingLevels());
			const concrete = this._adaptiveLastResolved ?? snapshot.thinkingLevel;
			if (concrete) {
				this.agent.state.thinkingLevel = this._clampThinkingLevel(concrete, this.getAvailableThinkingLevels());
			}
		} else {
			this._adaptiveReasoning = false;
			this._adaptiveLastResolved = undefined;
			// Session JSONL usually already restored thinking; prefer the live snapshot if it differs.
			if (snapshot.thinkingLevel && this.agent.state.thinkingLevel !== snapshot.thinkingLevel) {
				this.agent.state.thinkingLevel = this._clampThinkingLevel(
					snapshot.thinkingLevel,
					this.getAvailableThinkingLevels(),
				);
			}
		}
		this._refreshPolicyPrompt();
	}

	/**
	 * Set follow-up message mode.
	 * Saves to settings.
	 */
	setFollowUpMode(mode: "all" | "one-at-a-time"): void {
		this.agent.followUpMode = mode;
		this.settingsManager.setFollowUpMode(mode);
	}

	// =========================================================================
	// Compaction
	// =========================================================================

	/**
	 * Manually compact the session context.
	 * Aborts current agent operation first.
	 * @param customInstructions Optional instructions for the compaction summary
	 */
	async compact(customInstructions?: string): Promise<CompactionResult> {
		this._disconnectFromAgent();
		await this.abort();
		this._compactionAbortController = new AbortController();
		this._emit({ type: "compaction_start", reason: "manual" });

		try {
			if (!this.model) {
				throw new Error(formatNoModelSelectedMessage());
			}

			const { apiKey, headers, env } = await this._getSummarizationRequestAuth(this.model);

			const pathEntries = this.sessionManager.getBranch();
			const settings = this._resolvedCompactionSettings();

			const preparation = prepareCompaction(pathEntries, settings);
			if (!preparation) {
				// Check why we can't compact
				const lastEntry = pathEntries[pathEntries.length - 1];
				if (lastEntry?.type === "compaction") {
					throw new Error("Already compacted");
				}
				throw new Error("Nothing to compact (session too small)");
			}

			let extensionCompaction: CompactionResult | undefined;
			let fromExtension = false;

			if (this._extensionRunner.hasHandlers("session_before_compact")) {
				const result = (await this._extensionRunner.emit({
					type: "session_before_compact",
					preparation,
					branchEntries: pathEntries,
					customInstructions,
					reason: "manual",
					willRetry: false,
					signal: this._compactionAbortController.signal,
				})) as SessionBeforeCompactResult | undefined;

				if (result?.cancel) {
					throw new Error("Compaction cancelled");
				}

				if (result?.compaction) {
					extensionCompaction = result.compaction;
					fromExtension = true;
				}
			}

			let summary: string;
			let firstKeptEntryId: string;
			let tokensBefore: number;
			let usage: Usage | undefined;
			let details: unknown;

			if (extensionCompaction) {
				// Extension provided compaction content
				summary = extensionCompaction.summary;
				firstKeptEntryId = extensionCompaction.firstKeptEntryId;
				tokensBefore = extensionCompaction.tokensBefore;
				usage = extensionCompaction.usage;
				details = extensionCompaction.details;
			} else {
				// Generate compaction result
				const result = await compact(
					preparation,
					this.model,
					apiKey,
					headers,
					customInstructions,
					this._compactionAbortController.signal,
					this.thinkingLevel,
					this.agent.streamFunction,
					env,
					this.settingsManager.getRetrySettings(),
					this._summarizationRetryCallbacks({ source: "compaction", reason: "manual" }),
				);
				summary = result.summary;
				firstKeptEntryId = result.firstKeptEntryId;
				tokensBefore = result.tokensBefore;
				usage = result.usage;
				details = result.details;
			}

			if (this._compactionAbortController.signal.aborted) {
				throw new Error("Compaction cancelled");
			}

			this.sessionManager.appendCompaction(summary, firstKeptEntryId, tokensBefore, details, fromExtension, usage);
			const newEntries = this.sessionManager.getEntries();
			const sessionContext = this.sessionManager.buildSessionContext();
			this.agent.state.messages = sessionContext.messages;
			const estimatedTokensAfter = estimateMessagesTokens(sessionContext.messages);

			// Get the saved compaction entry for the extension event
			const savedCompactionEntry = newEntries.find((e) => e.type === "compaction" && e.summary === summary) as
				| CompactionEntry
				| undefined;

			if (this._extensionRunner && savedCompactionEntry) {
				await this._extensionRunner.emit({
					type: "session_compact",
					compactionEntry: savedCompactionEntry,
					fromExtension,
					reason: "manual",
					willRetry: false,
				});
			}

			const compactionResult: CompactionResult = {
				summary,
				firstKeptEntryId,
				tokensBefore,
				estimatedTokensAfter,
				usage,
				details,
			};
			// Full skill catalogs are large — drop them after compaction to free tokens.
			this._applyPostCompactionSystemPrompt();
			this._emit({
				type: "compaction_end",
				reason: "manual",
				result: compactionResult,
				aborted: false,
				willRetry: false,
			});
			return compactionResult;
		} catch (error) {
			const message = error instanceof Error ? error.message : String(error);
			const aborted = message === "Compaction cancelled" || (error instanceof Error && error.name === "AbortError");
			this._emit({
				type: "compaction_end",
				reason: "manual",
				result: undefined,
				aborted,
				willRetry: false,
				errorMessage: aborted ? undefined : `Compaction failed: ${message}`,
			});
			throw error;
		} finally {
			this._compactionAbortController = undefined;
			this._reconnectToAgent();
		}
	}

	/**
	 * Cancel in-progress compaction (manual or auto).
	 */
	abortCompaction(): void {
		this._compactionAbortController?.abort();
		this._autoCompactionAbortController?.abort();
	}

	/**
	 * Cancel in-progress branch summarization.
	 */
	abortBranchSummary(): void {
		this._branchSummaryAbortController?.abort();
	}

	/**
	 * Check if compaction is needed and run it.
	 * Called after agent_end and before prompt submission.
	 *
	 * Two cases:
	 * 1. Overflow: LLM returned context overflow error, remove error message from agent state, compact, auto-retry
	 * 2. Threshold: Context over threshold, compact, NO auto-retry (user continues manually)
	 *
	 * @param assistantMessage The assistant message to check
	 * @param skipAbortedCheck If false, include aborted messages (for pre-prompt check). Default: true
	 */
	private async _checkCompaction(assistantMessage: AssistantMessage, skipAbortedCheck = true): Promise<boolean> {
		const settings = this.settingsManager.getCompactionSettings();
		if (!settings.enabled) return false;
		// Threshold uses 80/20 when reserveTokens is unset (resolved inside shouldCompact).

		// Skip if message was aborted (user cancelled) - unless skipAbortedCheck is false
		if (skipAbortedCheck && assistantMessage.stopReason === "aborted") return false;

		const contextWindow = this.model?.contextWindow ?? 0;

		// Skip overflow check if the message came from a different model.
		// This handles the case where user switched from a smaller-context model (e.g. opus)
		// to a larger-context model (e.g. codex) - the overflow error from the old model
		// shouldn't trigger compaction for the new model.
		const sameModel =
			this.model && assistantMessage.provider === this.model.provider && assistantMessage.model === this.model.id;

		// Skip compaction checks if this assistant message is older than the latest
		// compaction boundary. This prevents a stale pre-compaction usage/error
		// from retriggering compaction on the first prompt after compaction.
		const compactionEntry = getLatestCompactionEntry(this.sessionManager.getBranch());
		const assistantIsFromBeforeCompaction =
			compactionEntry !== null && assistantMessage.timestamp <= new Date(compactionEntry.timestamp).getTime();
		if (assistantIsFromBeforeCompaction) {
			return false;
		}

		// Case 1: Overflow - LLM returned context overflow error, or reported usage exceeded
		// the configured window. A successful response over the configured window should compact
		// but must not retry: the assistant answer already completed and agent.continue() cannot
		// continue from an assistant message.
		if (sameModel && isContextOverflow(assistantMessage, contextWindow)) {
			const willRetry = assistantMessage.stopReason !== "stop";

			if (!willRetry) {
				return await this._runAutoCompaction("overflow", false);
			}

			if (this._overflowRecoveryAttempted) {
				this._emit({
					type: "compaction_end",
					reason: "overflow",
					result: undefined,
					aborted: false,
					willRetry: false,
					errorMessage:
						"Context overflow recovery failed after one compact-and-retry attempt. Try reducing context or switching to a larger-context model.",
				});
				return false;
			}

			this._overflowRecoveryAttempted = true;
			// Remove the error message from agent state (it IS saved to session for history,
			// but we don't want it in context for the retry)
			const messages = this.agent.state.messages;
			if (messages.length > 0 && messages[messages.length - 1].role === "assistant") {
				this.agent.state.messages = messages.slice(0, -1);
			}
			return await this._runAutoCompaction("overflow", willRetry);
		}

		// Case 2: Threshold - context is getting large
		// For error messages or all-zero usage messages, estimate from the last valid response.
		// This ensures sessions that hit persistent API errors (e.g. 529) or malformed zero-usage
		// responses can still compact and do not reset context accounting.
		let contextTokens: number;
		const directContextTokens = assistantMessage.usage ? calculateContextTokens(assistantMessage.usage) : 0;
		if (assistantMessage.stopReason === "error" || directContextTokens === 0) {
			const messages = this.agent.state.messages;
			const estimate = estimateContextTokens(messages);
			if (estimate.lastUsageIndex === null) return false; // No usage data at all
			// Verify the usage source is post-compaction. Kept pre-compaction messages
			// have stale usage reflecting the old (larger) context and would falsely
			// trigger compaction right after one just finished.
			const usageMsg = messages[estimate.lastUsageIndex];
			if (
				compactionEntry &&
				usageMsg.role === "assistant" &&
				(usageMsg as AssistantMessage).timestamp <= new Date(compactionEntry.timestamp).getTime()
			) {
				return false;
			}
			contextTokens = estimate.tokens;
		} else {
			contextTokens = directContextTokens;
		}
		if (shouldCompact(contextTokens, contextWindow, settings)) {
			return await this._runAutoCompaction("threshold", false);
		}
		return false;
	}

	/**
	 * Internal: Run auto-compaction with events.
	 */
	private async _runAutoCompaction(reason: "overflow" | "threshold", willRetry: boolean): Promise<boolean> {
		const settings = this._resolvedCompactionSettings();
		let started = false;

		try {
			if (!this.model) {
				return false;
			}

			let apiKey: string | undefined;
			let headers: Record<string, string> | undefined;
			let env: Record<string, string> | undefined;
			if (this.agent.streamFunction === streamSimple) {
				({ apiKey, headers, env } = await this._getRequiredRequestAuth(this.model));
			} else {
				({ apiKey, headers, env } = await this._getSummarizationRequestAuth(this.model));
			}

			const pathEntries = this.sessionManager.getBranch();

			const preparation = prepareCompaction(pathEntries, settings);
			if (!preparation) {
				return false;
			}

			this._emit({ type: "compaction_start", reason });
			this._autoCompactionAbortController = new AbortController();
			started = true;

			let extensionCompaction: CompactionResult | undefined;
			let fromExtension = false;

			if (this._extensionRunner.hasHandlers("session_before_compact")) {
				const extensionResult = (await this._extensionRunner.emit({
					type: "session_before_compact",
					preparation,
					branchEntries: pathEntries,
					customInstructions: undefined,
					reason,
					willRetry,
					signal: this._autoCompactionAbortController.signal,
				})) as SessionBeforeCompactResult | undefined;

				if (extensionResult?.cancel) {
					this._emit({
						type: "compaction_end",
						reason,
						result: undefined,
						aborted: true,
						willRetry: false,
					});
					return false;
				}

				if (extensionResult?.compaction) {
					extensionCompaction = extensionResult.compaction;
					fromExtension = true;
				}
			}

			let summary: string;
			let firstKeptEntryId: string;
			let tokensBefore: number;
			let usage: Usage | undefined;
			let details: unknown;

			if (extensionCompaction) {
				// Extension provided compaction content
				summary = extensionCompaction.summary;
				firstKeptEntryId = extensionCompaction.firstKeptEntryId;
				tokensBefore = extensionCompaction.tokensBefore;
				usage = extensionCompaction.usage;
				details = extensionCompaction.details;
			} else {
				// Generate compaction result
				const compactResult = await compact(
					preparation,
					this.model,
					apiKey,
					headers,
					undefined,
					this._autoCompactionAbortController.signal,
					this.thinkingLevel,
					this.agent.streamFunction,
					env,
					this.settingsManager.getRetrySettings(),
					this._summarizationRetryCallbacks({ source: "compaction", reason }),
				);
				summary = compactResult.summary;
				firstKeptEntryId = compactResult.firstKeptEntryId;
				tokensBefore = compactResult.tokensBefore;
				usage = compactResult.usage;
				details = compactResult.details;
			}

			if (this._autoCompactionAbortController.signal.aborted) {
				this._emit({
					type: "compaction_end",
					reason,
					result: undefined,
					aborted: true,
					willRetry: false,
				});
				return false;
			}

			this.sessionManager.appendCompaction(summary, firstKeptEntryId, tokensBefore, details, fromExtension, usage);
			const newEntries = this.sessionManager.getEntries();
			const sessionContext = this.sessionManager.buildSessionContext();
			this.agent.state.messages = sessionContext.messages;
			const estimatedTokensAfter = estimateMessagesTokens(sessionContext.messages);

			// Get the saved compaction entry for the extension event
			const savedCompactionEntry = newEntries.find((e) => e.type === "compaction" && e.summary === summary) as
				| CompactionEntry
				| undefined;

			if (this._extensionRunner && savedCompactionEntry) {
				await this._extensionRunner.emit({
					type: "session_compact",
					compactionEntry: savedCompactionEntry,
					fromExtension,
					reason,
					willRetry,
				});
			}

			const result: CompactionResult = {
				summary,
				firstKeptEntryId,
				tokensBefore,
				estimatedTokensAfter,
				usage,
				details,
			};
			// Full skill catalogs are large — drop them after compaction to free tokens.
			this._applyPostCompactionSystemPrompt();
			this._emit({ type: "compaction_end", reason, result, aborted: false, willRetry });

			if (willRetry) {
				const messages = this.agent.state.messages;
				const lastMsg = messages[messages.length - 1];
				if (lastMsg?.role === "assistant" && (lastMsg as AssistantMessage).stopReason === "error") {
					this.agent.state.messages = messages.slice(0, -1);
				}
				return true;
			}

			// Auto-compaction can complete while follow-up/steering/custom messages are waiting.
			// Continue once so queued messages are delivered.
			return this.agent.hasQueuedMessages();
		} catch (error) {
			const errorMessage = error instanceof Error ? error.message : "compaction failed";
			if (started) {
				this._emit({
					type: "compaction_end",
					reason,
					result: undefined,
					aborted: false,
					willRetry: false,
					errorMessage:
						reason === "overflow"
							? `Context overflow recovery failed: ${errorMessage}`
							: `Auto-compaction failed: ${errorMessage}`,
				});
			}
			return false;
		} finally {
			this._autoCompactionAbortController = undefined;
		}
	}

	/**
	 * Compaction settings with the 80/20 reserve resolved against the active model.
	 * Call sites that only check the threshold still pass the unresolved settings into
	 * {@link shouldCompact}, which resolves again; this helper is for prepare/compact paths
	 * that need a concrete reserve for summarization budgets.
	 */
	private _resolvedCompactionSettings(): CompactionSettings {
		const settings = this.settingsManager.getCompactionSettings();
		return {
			...settings,
			reserveTokens: resolveCompactionReserveTokens(this.model?.contextWindow ?? 0, settings.reserveTokens),
			keepRecentTokens: resolveCompactionKeepRecentTokens(this.model?.contextWindow ?? 0, settings.keepRecentTokens),
		};
	}

	/**
	 * Toggle auto-compaction setting.
	 */
	setAutoCompactionEnabled(enabled: boolean): void {
		this.settingsManager.setCompactionEnabled(enabled);
	}

	/** Whether auto-compaction is enabled */
	get autoCompactionEnabled(): boolean {
		return this.settingsManager.getCompactionEnabled();
	}

	async bindExtensions(bindings: ExtensionBindings): Promise<void> {
		if (bindings.uiContext !== undefined) {
			this._extensionUIContext = bindings.uiContext;
		}
		if (bindings.mode !== undefined) {
			this._extensionMode = bindings.mode;
		}
		if (bindings.commandContextActions !== undefined) {
			this._extensionCommandContextActions = bindings.commandContextActions;
		}
		if (bindings.abortHandler !== undefined) {
			this._extensionAbortHandler = bindings.abortHandler;
		}
		if (bindings.shutdownHandler !== undefined) {
			this._extensionShutdownHandler = bindings.shutdownHandler;
		}
		if (bindings.onError !== undefined) {
			this._extensionErrorListener = bindings.onError;
		}

		this._applyExtensionBindings(this._extensionRunner);
		await this._extensionRunner.emit(this._sessionStartEvent);
		await this.extendResourcesFromExtensions(this._sessionStartEvent.reason === "reload" ? "reload" : "startup");
	}

	private async extendResourcesFromExtensions(reason: "startup" | "reload"): Promise<void> {
		if (!this._extensionRunner.hasHandlers("resources_discover")) {
			return;
		}

		const { skillPaths, promptPaths, themePaths } = await this._extensionRunner.emitResourcesDiscover(
			this._cwd,
			reason,
		);

		if (skillPaths.length === 0 && promptPaths.length === 0 && themePaths.length === 0) {
			return;
		}

		const extensionPaths: ResourceExtensionPaths = {
			skillPaths: this.buildExtensionResourcePaths(skillPaths),
			promptPaths: this.buildExtensionResourcePaths(promptPaths),
			themePaths: this.buildExtensionResourcePaths(themePaths),
		};

		this._resourceLoader.extendResources(extensionPaths);
		this._baseSystemPrompt = this._rebuildSystemPrompt(this.getActiveToolNames());
		this.agent.state.systemPrompt = this._baseSystemPrompt;
		this._recordSystemPromptIfChanged("refresh");
	}

	private buildExtensionResourcePaths(entries: Array<{ path: string; extensionPath: string }>): Array<{
		path: string;
		metadata: { source: string; scope: "temporary"; origin: "top-level"; baseDir?: string };
	}> {
		return entries.map((entry) => {
			const source = this.getExtensionSourceLabel(entry.extensionPath);
			const baseDir = entry.extensionPath.startsWith("<") ? undefined : dirname(entry.extensionPath);
			return {
				path: entry.path,
				metadata: {
					source,
					scope: "temporary",
					origin: "top-level",
					baseDir,
				},
			};
		});
	}

	private getExtensionSourceLabel(extensionPath: string): string {
		if (extensionPath.startsWith("<")) {
			return `extension:${extensionPath.replace(/[<>]/g, "")}`;
		}
		const base = basename(extensionPath);
		const name = base.replace(/\.(ts|js)$/, "");
		return `extension:${name}`;
	}

	private _applyExtensionBindings(runner: ExtensionRunner): void {
		runner.setUIContext(this._extensionUIContext, this._extensionMode);
		runner.bindCommandContext(this._extensionCommandContextActions);

		this._extensionErrorUnsubscriber?.();
		this._extensionErrorUnsubscriber = this._extensionErrorListener
			? runner.onError(this._extensionErrorListener)
			: undefined;
	}

	private _refreshCurrentModelFromRegistry(): void {
		const currentModel = this.model;
		if (!currentModel) {
			return;
		}

		const refreshedModel = this._modelRuntime.getModel(currentModel.provider, currentModel.id);
		if (!refreshedModel || refreshedModel === currentModel) {
			return;
		}

		this.agent.state.model = refreshedModel;
	}

	private _bindExtensionCore(runner: ExtensionRunner): void {
		const getCommands = (): SlashCommandInfo[] => {
			const extensionCommands: SlashCommandInfo[] = runner.getRegisteredCommands().map((command) => ({
				name: command.invocationName,
				description: command.description,
				source: "extension",
				sourceInfo: command.sourceInfo,
			}));

			const templates: SlashCommandInfo[] = this.promptTemplates.map((template) => ({
				name: template.name,
				description: template.description,
				source: "prompt",
				sourceInfo: template.sourceInfo,
			}));

			const skills: SlashCommandInfo[] = this._resourceLoader.getSkills().skills.map((skill) => ({
				name: `skill:${skill.name}`,
				description: skill.description,
				source: "skill",
				sourceInfo: skill.sourceInfo,
			}));

			return [...extensionCommands, ...templates, ...skills];
		};

		runner.bindCore(
			{
				sendMessage: (message, options) => {
					this.sendCustomMessage(message, options).catch((err) => {
						runner.emitError({
							extensionPath: "<runtime>",
							event: "send_message",
							error: err instanceof Error ? err.message : String(err),
						});
					});
				},
				sendUserMessage: (content, options) => {
					this.sendUserMessage(content, options).catch((err) => {
						runner.emitError({
							extensionPath: "<runtime>",
							event: "send_user_message",
							error: err instanceof Error ? err.message : String(err),
						});
					});
				},
				appendEntry: (customType, data) => {
					const entryId = this.sessionManager.appendCustomEntry(customType, data);
					const entry = this.sessionManager.getEntry(entryId);
					if (entry) {
						this._emit({ type: "entry_appended", entry });
					}
				},
				setSessionName: (name) => {
					this.setSessionName(name);
				},
				getSessionName: () => {
					return this.sessionManager.getSessionName();
				},
				setLabel: (entryId, label) => {
					this.sessionManager.appendLabelChange(entryId, label);
				},
				getActiveTools: () => this.getActiveToolNames(),
				getAllTools: () => this.getAllTools(),
				setActiveTools: (toolNames) => this.setActiveToolsByName(toolNames),
				refreshTools: () => this._refreshToolRegistry(),
				getCommands,
				setModel: async (model) => {
					if (!this._modelRuntime.hasConfiguredAuth(model.provider)) return false;
					await this.setModel(model);
					return true;
				},
				getThinkingLevel: () => this.thinkingLevel,
				setThinkingLevel: (level) => this.setThinkingLevel(level),
			},
			{
				getModel: () => this.model,
				getScopedModels: () => this._scopedModels,
				isIdle: () => this.isIdle,
				isProjectTrusted: () => this.settingsManager.isProjectTrusted(),
				getSignal: () => this.agent.signal,
				abort: () => {
					if (this._extensionAbortHandler) {
						this._extensionAbortHandler();
						return;
					}
					void this.abort();
				},
				hasPendingMessages: () => this.pendingMessageCount > 0,
				shutdown: () => {
					this._extensionShutdownHandler?.();
				},
				getContextUsage: () => this.getContextUsage(),
				compact: (options) => {
					void (async () => {
						try {
							const result = await this.compact(options?.customInstructions);
							options?.onComplete?.(result);
						} catch (error) {
							const err = error instanceof Error ? error : new Error(String(error));
							options?.onError?.(err);
						}
					})();
				},
				getSystemPrompt: () => this.systemPrompt,
				getSystemPromptOptions: () => this._baseSystemPromptOptions,
			},
			{
				registerProvider: (name, config) => {
					this._modelRuntime.registerProvider(name, config);
					this._refreshCurrentModelFromRegistry();
				},
				registerNativeProvider: (provider) => {
					this._modelRuntime.registerNativeProvider(provider);
					this._refreshCurrentModelFromRegistry();
				},
				unregisterProvider: (name) => {
					this._modelRuntime.unregisterProvider(name);
					this._refreshCurrentModelFromRegistry();
				},
			},
		);
	}

	private _refreshToolRegistry(options?: { activeToolNames?: string[]; includeAllExtensionTools?: boolean }): void {
		const previousRegistryNames = new Set(this._toolRegistry.keys());
		const previousActiveToolNames = this.getActiveToolNames();
		const allowedToolNames = this._allowedToolNames;
		const excludedToolNames = this._excludedToolNames;
		const isAllowedTool = (name: string): boolean =>
			(!allowedToolNames || allowedToolNames.has(name)) && !excludedToolNames?.has(name);

		const registeredTools = this._extensionRunner.getAllRegisteredTools();
		const allCustomTools = [
			...registeredTools,
			...this._customTools.map((definition) => ({
				definition,
				sourceInfo: createSyntheticSourceInfo(`<sdk:${definition.name}>`, { source: "sdk" }),
			})),
		].filter((tool) => isAllowedTool(tool.definition.name));
		const definitionRegistry = new Map<string, ToolDefinitionEntry>(
			Array.from(this._baseToolDefinitions.entries())
				.filter(([name]) => isAllowedTool(name))
				.map(([name, definition]) => [
					name,
					{
						definition,
						sourceInfo: createSyntheticSourceInfo(`<builtin:${name}>`, { source: "builtin" }),
					},
				]),
		);
		for (const tool of allCustomTools) {
			definitionRegistry.set(tool.definition.name, {
				definition: tool.definition,
				sourceInfo: tool.sourceInfo,
			});
		}
		this._toolDefinitions = definitionRegistry;
		this._toolPromptSnippets = new Map(
			Array.from(definitionRegistry.values())
				.map(({ definition }) => {
					const snippet = this._normalizePromptSnippet(definition.promptSnippet);
					return snippet ? ([definition.name, snippet] as const) : undefined;
				})
				.filter((entry): entry is readonly [string, string] => entry !== undefined),
		);
		this._toolPromptGuidelines = new Map(
			Array.from(definitionRegistry.values())
				.map(({ definition }) => {
					const guidelines = this._normalizePromptGuidelines(definition.promptGuidelines);
					return guidelines.length > 0 ? ([definition.name, guidelines] as const) : undefined;
				})
				.filter((entry): entry is readonly [string, string[]] => entry !== undefined),
		);
		const runner = this._extensionRunner;
		const wrappedExtensionTools = wrapRegisteredTools(allCustomTools, runner);
		const wrappedBuiltInTools = wrapRegisteredTools(
			Array.from(this._baseToolDefinitions.values())
				.filter((definition) => isAllowedTool(definition.name))
				.map((definition) => ({
					definition,
					sourceInfo: createSyntheticSourceInfo(`<builtin:${definition.name}>`, { source: "builtin" }),
				})),
			runner,
		);

		const toolRegistry = new Map(wrappedBuiltInTools.map((tool) => [tool.name, tool]));
		for (const tool of wrappedExtensionTools as AgentTool[]) {
			toolRegistry.set(tool.name, tool);
		}
		this._toolRegistry = toolRegistry;

		const nextActiveToolNames = (
			options?.activeToolNames ? [...options.activeToolNames] : [...previousActiveToolNames]
		).filter((name) => isAllowedTool(name));

		if (allowedToolNames) {
			for (const toolName of this._toolRegistry.keys()) {
				if (allowedToolNames.has(toolName)) {
					nextActiveToolNames.push(toolName);
				}
			}
		} else if (options?.includeAllExtensionTools) {
			for (const tool of wrappedExtensionTools) {
				nextActiveToolNames.push(tool.name);
			}
		} else if (!options?.activeToolNames) {
			for (const toolName of this._toolRegistry.keys()) {
				if (!previousRegistryNames.has(toolName)) {
					nextActiveToolNames.push(toolName);
				}
			}
		}

		this.setActiveToolsByName([...new Set(nextActiveToolNames)]);
	}

	private _buildRuntime(options: {
		activeToolNames?: string[];
		flagValues?: Map<string, boolean | string>;
		includeAllExtensionTools?: boolean;
	}): void {
		const autoResizeImages = this.settingsManager.getImageAutoResize();
		const shellCommandPrefix = this.settingsManager.getShellCommandPrefix();
		const shellPath = this.settingsManager.getShellPath();

		// Build a command guard wired to the canonical interaction mode, read live
		// at call time so `/modes` and `/auto` switches take effect immediately
		// without a session rebuild.
		// Ask: confirm every bash command + every file mutation.
		// Normal: flagged bash asks (interactive confirm), edits run directly.
		// Auto: flagged bash goes through the LLM safety gate (fail-closed), edits
		// run directly.
		const commandGuard: BashCommandGuard = (command) =>
			guardBashCommand({
				command,
				mode: this._interactionMode,
				modelRuntime: this._modelRuntime,
				model: this.model,
				confirm: this._confirmCallback,
				cwd: this._cwd,
				protectedPaths: this.settingsManager.getProtectedPaths(),
			});

		// File mutations confirm only in Ask mode; without a human to ask, they
		// fail closed (deny) instead of silently running. Normal/Auto run directly.
		const confirmMutation = (title: string, message: string): Promise<boolean> => {
			if (this._interactionMode !== "ask") return Promise.resolve(true);
			const callback = this._confirmCallback;
			return callback ? callback(title, message) : Promise.resolve(false);
		};

		// Auto Mode: approved bash runs under a native OS write-fence (Seatbelt on
		// macOS), composable with the fail-closed LLM gate. Ask/Normal stay native.
		// The fence allows writes to the workspace, temp, and standard home
		// state/cache dirs, denying everything else.
		const sandboxedBashOps = createSandboxedBashOperations({
			mode: "workspace-write",
			workspace: this._cwd,
			shellPath,
		});
		const nativeBashOps = createLocalBashOperations({ shellPath });
		const bashOperations: BashOperations = {
			exec: (command, cwd, opts) => {
				const ops = this._interactionMode === "auto" ? sandboxedBashOps : nativeBashOps;
				return ops.exec(command, cwd, opts);
			},
		};

		const baseToolDefinitions = this._baseToolsOverride
			? Object.fromEntries(
					Object.entries(this._baseToolsOverride).map(([name, tool]) => [
						name,
						createToolDefinitionFromAgentTool(tool),
					]),
				)
			: createAllToolDefinitions(this._cwd, {
					goal: {
						load: () => this.getGoal(),
						persist: (goal) => this.persistGoal(goal),
						onChange: (goal) => this._emit({ type: "goal_changed", ...(goal ? { goal } : {}) }),
					},
					read: { autoResizeImages },
					bash: { commandPrefix: shellCommandPrefix, shellPath, commandGuard, operations: bashOperations },
					edit: { confirmMutation },
					write: { confirmMutation },
					subagent: {
						getToolRegistry: () => this._toolRegistry,
						getSessionId: () => this.sessionId,
						resolveModel: (spec) => this._resolveSubagentModel(spec),
						getStreamFn: () => this.agent.streamFunction,
						getApiKey: () => this.agent.getApiKey,
						getSettings: () => this.settingsManager.getSubagentSettings(),
						onEvent: (event) => this._emitSubagentEvent(event),
						onComplete: (id, result) => this._injectSubagentReport(id, result),
						getActiveSubagentRuns: () => this._activeSubagentRuns,
						onRegister: (id, cancel) => {
							this._subagentCancellers.set(id, cancel);
							this._notifyPeersOfNewAgent(id);
						},
						claimName: (id, preferred, task) => {
							if (task) this._subagentTaskExcerpts.set(id, task.slice(0, 120));
							return this._subagentNames().claim(id, preferred);
						},
						getActiveAgents: () =>
							[...this._subagentRuns.values()]
								.filter((run) => run.status === "running")
								.map((run) => ({ tag: formatAgentTag(run.name), task: run.task.slice(0, 80) })),
						onUnregister: (id) => {
							this._subagentCancellers.delete(id);
							this._subagentSteerers.delete(id);
							this._subagentTaskExcerpts.delete(id);
						},
						// Web of Thoughts (WoT): shared peer-messaging bus for sub-agents.
						getMessageBus: () => this.subagentMessageBus,
						onRegisterSteer: (id, steer) => {
							this._subagentSteerers.set(id, steer);
						},
					},
					sendToSubagent: {
						send: (to, text) => this.sendMessageToSubagent(to, text),
						getActiveRefs: () =>
							this._subagentNames()
								.active()
								.map((entry) => entry.tag),
					},
					stopSubagent: {
						stop: (id) => this.cancelSubagent(id),
						stopAll: () => {
							const before = this._subagentCancellers.size;
							this.cancelAllSubagents();
							return before;
						},
						getActiveRefs: () => [...this._subagentCancellers.keys()].map((id) => this._subagentTag(id)),
					},
					mcpResources: {
						list: (serverKey) => this._ensureMcpManager().listResources(serverKey),
						read: (serverKey, uri) => this._ensureMcpManager().readResource(serverKey, uri),
					},
					// Text-only models get an OCR visual layer on browser snapshots so
					// canvas/image/rendered text is readable (Florence-2 by default).
					browser: {
						isTextOnlyModel: () => !this.model?.input?.includes("image"),
					},
				});

		this._baseToolDefinitions = new Map(
			Object.entries(baseToolDefinitions).map(([name, tool]) => [name, tool as ToolDefinition]),
		);

		const extensionsResult = this._resourceLoader.getExtensions();
		if (options.flagValues) {
			for (const [name, value] of options.flagValues) {
				extensionsResult.runtime.flagValues.set(name, value);
			}
		}

		this._extensionRunner = new ExtensionRunner(
			extensionsResult.extensions,
			extensionsResult.runtime,
			this._cwd,
			this.sessionManager,
			new ModelRegistry(this._modelRuntime),
		);
		if (this._extensionRunnerRef) {
			this._extensionRunnerRef.current = this._extensionRunner;
		}
		this._bindExtensionCore(this._extensionRunner);
		this._applyExtensionBindings(this._extensionRunner);

		const defaultActiveToolNames = this._baseToolsOverride
			? Object.keys(this._baseToolsOverride)
			: ["read", "bash", "edit", "write"];
		const baseActiveToolNames = options.activeToolNames ?? defaultActiveToolNames;
		this._refreshToolRegistry({
			activeToolNames: baseActiveToolNames,
			includeAllExtensionTools: options.includeAllExtensionTools,
		});
	}

	async reload(options?: { beforeSessionStart?: () => void | Promise<void> }): Promise<void> {
		const previousFlagValues = this._extensionRunner.getFlagValues();
		await emitSessionShutdownEvent(this._extensionRunner, { type: "session_shutdown", reason: "reload" });
		await this.settingsManager.reload();
		this.syncQueueModesFromSettings();
		resetApiProviders();
		await this._resourceLoader.reload();
		this._buildRuntime({
			activeToolNames: this.getActiveToolNames(),
			flagValues: previousFlagValues,
			includeAllExtensionTools: true,
		});

		const hasBindings =
			this._extensionUIContext ||
			this._extensionCommandContextActions ||
			this._extensionShutdownHandler ||
			this._extensionErrorListener;
		if (hasBindings) {
			await options?.beforeSessionStart?.();
			await this._extensionRunner.emit({ type: "session_start", reason: "reload" });
			await this.extendResourcesFromExtensions("reload");
		}
	}

	// =========================================================================
	// Auto-Retry
	// =========================================================================

	/**
	 * Check if an error is retryable (overloaded, rate limit, server errors).
	 * Context overflow errors are NOT retryable (handled by compaction instead).
	 */
	private _isRetryableError(message: AssistantMessage): boolean {
		// Context overflow is handled by compaction, not retry.
		if (isContextOverflow(message, this.model?.contextWindow ?? 0)) return false;
		return isRetryableAssistantError(message);
	}

	/**
	 * Retry policy + callbacks shared by compaction and branch-summary summarization calls.
	 * Uses the same `settings.retry` budget/backoff as agent-turn retries so a single transient
	 * stream drop no longer fails the whole operation. `source` carries the context
	 * the TUI needs to render the retry and recreate the underlying indicator.
	 */
	private _summarizationRetryCallbacks(
		source: { source: "branchSummary" } | { source: "compaction"; reason: "manual" | "threshold" | "overflow" },
	): RetryCallbacks {
		return {
			onRetryScheduled: (attempt, maxAttempts, delayMs, errorMessage) => {
				this._emit({
					type: "summarization_retry_scheduled",
					attempt,
					maxAttempts,
					delayMs,
					errorMessage,
				});
			},
			onRetryAttemptStart: () => {
				this._emit({
					type: "summarization_retry_attempt_start",
					...source,
				});
			},
			onRetryFinished: () => {
				this._emit({ type: "summarization_retry_finished" });
			},
		};
	}

	/**
	 * Prepare a retryable error for continuation with exponential backoff.
	 * @returns true if the caller should continue the agent, false otherwise
	 */
	private async _prepareRetry(message: AssistantMessage): Promise<boolean> {
		const settings = this.settingsManager.getRetrySettings();
		if (!settings.enabled) {
			return false;
		}

		this._retryAttempt++;

		if (this._retryAttempt > settings.maxRetries) {
			// Preserve the completed attempt count so post-run handling can emit the final failure.
			this._retryAttempt--;
			return false;
		}

		const delayMs = settings.baseDelayMs * 2 ** (this._retryAttempt - 1);

		this._emit({
			type: "auto_retry_start",
			attempt: this._retryAttempt,
			maxAttempts: settings.maxRetries,
			delayMs,
			errorMessage: message.errorMessage || "Unknown error",
		});

		// Remove error message from agent state (keep in session for history)
		const messages = this.agent.state.messages;
		if (messages.length > 0 && messages[messages.length - 1].role === "assistant") {
			this.agent.state.messages = messages.slice(0, -1);
		}

		// Wait with exponential backoff (abortable)
		this._retryAbortController = new AbortController();
		try {
			await sleep(delayMs, this._retryAbortController.signal);
		} catch {
			// Aborted during sleep - emit end event so UI can clean up
			const attempt = this._retryAttempt;
			this._retryAttempt = 0;
			this._emit({
				type: "auto_retry_end",
				success: false,
				attempt,
				finalError: "Retry cancelled",
			});
			return false;
		} finally {
			this._retryAbortController = undefined;
		}

		return true;
	}

	/**
	 * Cancel in-progress retry.
	 */
	abortRetry(): void {
		this._retryAbortController?.abort();
	}

	/** Whether auto-retry is currently in progress */
	get isRetrying(): boolean {
		return this._retryAbortController !== undefined;
	}

	/** Whether auto-retry is enabled */
	get autoRetryEnabled(): boolean {
		return this.settingsManager.getRetryEnabled();
	}

	/**
	 * Toggle auto-retry setting.
	 */
	setAutoRetryEnabled(enabled: boolean): void {
		this.settingsManager.setRetryEnabled(enabled);
	}

	// =========================================================================
	// Bash Execution
	// =========================================================================

	/**
	 * Execute a bash command.
	 * Adds result to agent context and session.
	 * @param command The bash command to execute
	 * @param onChunk Optional streaming callback for output
	 * @param options.excludeFromContext If true, command output won't be sent to LLM (!! prefix)
	 * @param options.id Optional identifier included in bash execution update events
	 * @param options.operations Custom BashOperations for remote execution
	 */
	async executeBash(
		command: string,
		onChunk?: (chunk: string) => void,
		options?: { excludeFromContext?: boolean; id?: string; operations?: BashOperations },
	): Promise<BashResult> {
		const abortController = new AbortController();
		this._bashAbortControllers.add(abortController);

		// Apply command prefix if configured (e.g., "shopt -s expand_aliases" for alias support)
		const prefix = this.settingsManager.getShellCommandPrefix();
		const shellPath = this.settingsManager.getShellPath();
		const resolvedCommand = prefix ? `${prefix}\n${command}` : command;

		try {
			const result = await executeBashWithOperations(
				resolvedCommand,
				this.sessionManager.getCwd(),
				options?.operations ?? createLocalBashOperations({ shellPath }),
				{
					onChunk: (delta) => {
						onChunk?.(delta);
						this._emit({ type: "bash_execution_update", id: options?.id, delta });
					},
					signal: abortController.signal,
				},
			);

			this.recordBashResult(command, result, options);
			return result;
		} finally {
			this._bashAbortControllers.delete(abortController);
		}
	}

	/**
	 * Record a bash execution result in session history.
	 * Used by executeBash and by extensions that handle bash execution themselves.
	 */
	recordBashResult(command: string, result: BashResult, options?: { excludeFromContext?: boolean }): void {
		const bashMessage: BashExecutionMessage = {
			role: "bashExecution",
			command,
			output: result.output,
			exitCode: result.exitCode,
			cancelled: result.cancelled,
			truncated: result.truncated,
			fullOutputPath: result.fullOutputPath,
			timestamp: Date.now(),
			excludeFromContext: options?.excludeFromContext,
		};

		// If agent is streaming, defer adding to avoid breaking tool_use/tool_result ordering
		if (this.isStreaming) {
			// Queue for later - will be flushed on agent_end
			this._pendingBashMessages.push(bashMessage);
		} else {
			// Add to agent state immediately
			this.agent.state.messages.push(bashMessage);

			// Save to session
			this.sessionManager.appendMessage(bashMessage);
		}
	}

	/**
	 * Cancel running bash command.
	 */
	abortBash(): void {
		for (const abortController of [...this._bashAbortControllers]) {
			abortController.abort();
		}
	}

	/** Whether a bash command is currently running */
	get isBashRunning(): boolean {
		return this._bashAbortControllers.size > 0;
	}

	/** Whether there are pending bash messages waiting to be flushed */
	get hasPendingBashMessages(): boolean {
		return this._pendingBashMessages.length > 0;
	}

	/**
	 * Flush pending bash messages to agent state and session.
	 * Called after agent turn completes to maintain proper message ordering.
	 */
	private _flushPendingBashMessages(): void {
		if (this._pendingBashMessages.length === 0) return;

		for (const bashMessage of this._pendingBashMessages) {
			// Add to agent state
			this.agent.state.messages.push(bashMessage);

			// Save to session
			this.sessionManager.appendMessage(bashMessage);
		}

		this._pendingBashMessages = [];
	}

	// =========================================================================
	// Session Management
	// =========================================================================

	/**
	 * Set a display name for the current session.
	 */
	setSessionName(name: string): void {
		this.sessionManager.appendSessionInfo(name);
		const event = { type: "session_info_changed", name: this.sessionManager.getSessionName() } as const;
		this._emit(event);
		void this._extensionRunner.emit(event);
	}

	// =========================================================================
	// Tree Navigation
	// =========================================================================

	/**
	 * Navigate to a different node in the session tree.
	 * Unlike fork() which creates a new session file, this stays in the same file.
	 *
	 * @param targetId The entry ID to navigate to
	 * @param options.summarize Whether user wants to summarize abandoned branch
	 * @param options.customInstructions Custom instructions for summarizer
	 * @param options.replaceInstructions If true, customInstructions replaces the default prompt
	 * @param options.label Label to attach to the branch summary entry
	 * @returns Result with editorText (if user message) and cancelled status
	 */
	async navigateTree(
		targetId: string,
		options: { summarize?: boolean; customInstructions?: string; replaceInstructions?: boolean; label?: string } = {},
	): Promise<{ editorText?: string; cancelled: boolean; aborted?: boolean; summaryEntry?: BranchSummaryEntry }> {
		if (this.isStreaming) {
			throw new Error("Wait for the current response to finish before navigating the session tree.");
		}

		const oldLeafId = this.sessionManager.getLeafId();

		// No-op if already at target
		if (targetId === oldLeafId) {
			return { cancelled: false };
		}

		// Model required for summarization
		if (options.summarize && !this.model) {
			throw new Error("No model available for summarization");
		}

		const targetEntry = this.sessionManager.getEntry(targetId);
		if (!targetEntry) {
			throw new Error(`Entry ${targetId} not found`);
		}

		// Collect entries to summarize (from old leaf to common ancestor)
		const { entries: entriesToSummarize, commonAncestorId } = collectEntriesForBranchSummary(
			this.sessionManager,
			oldLeafId,
			targetId,
		);

		// Prepare event data - mutable so extensions can override
		let customInstructions = options.customInstructions;
		let replaceInstructions = options.replaceInstructions;
		let label = options.label;

		const preparation: TreePreparation = {
			targetId,
			oldLeafId,
			commonAncestorId,
			entriesToSummarize,
			userWantsSummary: options.summarize ?? false,
			customInstructions,
			replaceInstructions,
			label,
		};

		// Set up abort controller for summarization
		this._branchSummaryAbortController = new AbortController();

		try {
			let extensionSummary: { summary: string; details?: unknown; usage?: Usage } | undefined;
			let fromExtension = false;

			// Emit session_before_tree event
			if (this._extensionRunner.hasHandlers("session_before_tree")) {
				const result = (await this._extensionRunner.emit({
					type: "session_before_tree",
					preparation,
					signal: this._branchSummaryAbortController.signal,
				})) as SessionBeforeTreeResult | undefined;

				if (result?.cancel) {
					return { cancelled: true };
				}

				if (result?.summary && options.summarize) {
					extensionSummary = result.summary;
					fromExtension = true;
				}

				// Allow extensions to override instructions and label
				if (result?.customInstructions !== undefined) {
					customInstructions = result.customInstructions;
				}
				if (result?.replaceInstructions !== undefined) {
					replaceInstructions = result.replaceInstructions;
				}
				if (result?.label !== undefined) {
					label = result.label;
				}
			}

			// Run default summarizer if needed
			let summaryText: string | undefined;
			let summaryDetails: unknown;
			let summaryUsage: Usage | undefined;
			if (options.summarize && entriesToSummarize.length > 0 && !extensionSummary) {
				const model = this.model!;
				const { apiKey, headers, env } = await this._getSummarizationRequestAuth(model);
				const branchSummarySettings = this.settingsManager.getBranchSummarySettings();
				const result = await generateBranchSummary(entriesToSummarize, {
					model,
					apiKey,
					headers,
					env,
					signal: this._branchSummaryAbortController.signal,
					customInstructions,
					replaceInstructions,
					reserveTokens: branchSummarySettings.reserveTokens,
					streamFn: this.agent.streamFunction,
					retry: this.settingsManager.getRetrySettings(),
					callbacks: this._summarizationRetryCallbacks({ source: "branchSummary" }),
				});
				if (result.aborted) {
					return { cancelled: true, aborted: true };
				}
				if (result.error) {
					throw new Error(result.error);
				}
				summaryText = result.summary;
				summaryUsage = result.usage;
				summaryDetails = {
					readFiles: result.readFiles || [],
					modifiedFiles: result.modifiedFiles || [],
				};
			} else if (extensionSummary) {
				summaryText = extensionSummary.summary;
				summaryDetails = extensionSummary.details;
				summaryUsage = extensionSummary.usage;
			}

			// Determine the new leaf position based on target type
			let newLeafId: string | null;
			let editorText: string | undefined;

			if (targetEntry.type === "message" && targetEntry.message.role === "user") {
				// User message: leaf = parent (null if root), text goes to editor
				newLeafId = targetEntry.parentId;
				editorText = contentText(targetEntry.message.content, "");
			} else if (targetEntry.type === "custom_message") {
				// Custom message: leaf = parent (null if root), text goes to editor
				newLeafId = targetEntry.parentId;
				editorText = contentText(targetEntry.content, "");
			} else {
				// Non-user message: leaf = selected node
				newLeafId = targetId;
			}

			// Switch leaf (with or without summary)
			// Summary is attached at the navigation target position (newLeafId), not the old branch
			let summaryEntry: BranchSummaryEntry | undefined;
			if (summaryText) {
				// Create summary at target position (can be null for root)
				const summaryId = this.sessionManager.branchWithSummary(
					newLeafId,
					summaryText,
					summaryDetails,
					fromExtension,
					summaryUsage,
				);
				summaryEntry = this.sessionManager.getEntry(summaryId) as BranchSummaryEntry;

				// Attach label to the summary entry
				if (label) {
					this.sessionManager.appendLabelChange(summaryId, label);
				}
			} else if (newLeafId === null) {
				// No summary, navigating to root - reset leaf
				this.sessionManager.resetLeaf();
			} else {
				// No summary, navigating to non-root
				this.sessionManager.branch(newLeafId);
			}

			// Attach label to target entry when not summarizing (no summary entry to label)
			if (label && !summaryText) {
				this.sessionManager.appendLabelChange(targetId, label);
			}

			// Update agent state
			const sessionContext = this.sessionManager.buildSessionContext();
			this.agent.state.messages = sessionContext.messages;

			// Restore the selected branch's policy before notifying clients.
			this._restoreSessionPolicy();
			this.agent.state.thinkingLevel = this._clampThinkingLevel(
				isPolicyThinkingLevel(sessionContext.thinkingLevel) ? sessionContext.thinkingLevel : "off",
				this.getAvailableThinkingLevels(),
			);
			// Record the selected branch even when navigation is followed immediately by exit.
			this.sessionManager.appendCustomEntry("porcupine.branch-selection", { targetId });
			this.sessionManager.forceFlushToDisk();
			this._refreshPolicyPrompt();
			await this._extensionRunner.emit({
				type: "session_tree",
				newLeafId: this.sessionManager.getLeafId(),
				oldLeafId,
				summaryEntry,
				fromExtension: summaryText ? fromExtension : undefined,
			});

			// Emit to custom tools

			return { editorText, cancelled: false, summaryEntry };
		} finally {
			this._branchSummaryAbortController = undefined;
		}
	}

	/**
	 * Get all user messages from session for fork selector.
	 */
	getUserMessagesForForking(): Array<{ entryId: string; text: string }> {
		const entries = this.sessionManager.getEntries();
		const result: Array<{ entryId: string; text: string }> = [];

		for (const entry of entries) {
			if (entry.type !== "message") continue;
			if (entry.message.role !== "user") continue;

			const text = contentText(entry.message.content, "");
			if (text) {
				result.push({ entryId: entry.id, text });
			}
		}

		return result;
	}

	/**
	 * Get session statistics. Aggregates over ALL session entries (including
	 * history that was compacted away), so token/cost totals reflect what was
	 * actually billed across the session.
	 */
	getSessionStats(): SessionStats {
		let userMessages = 0;
		let assistantMessages = 0;
		let toolResults = 0;
		let totalMessages = 0;
		let toolCalls = 0;
		const usageTotals = createUsageTotals();

		for (const entry of this.sessionManager.getEntries()) {
			if ((entry.type === "branch_summary" || entry.type === "compaction") && entry.usage) {
				addUsageToTotals(usageTotals, entry.usage);
			}
			if (entry.type !== "message") continue;
			totalMessages++;
			const message = entry.message;
			if (message.role === "user") {
				userMessages++;
			} else if (message.role === "toolResult") {
				toolResults++;
				if (message.usage) {
					addUsageToTotals(usageTotals, message.usage);
				}
			} else if (message.role === "assistant") {
				assistantMessages++;
				const assistantMsg = message as AssistantMessage;
				if (Array.isArray(assistantMsg.content)) {
					toolCalls += assistantMsg.content.filter((c) => c.type === "toolCall").length;
				}
				addUsageToTotals(usageTotals, assistantMsg.usage);
			}
		}

		return {
			sessionFile: this.sessionFile,
			sessionId: this.sessionId,
			userMessages,
			assistantMessages,
			toolCalls,
			toolResults,
			totalMessages,
			tokens: {
				input: usageTotals.input,
				output: usageTotals.output,
				cacheRead: usageTotals.cacheRead,
				cacheWrite: usageTotals.cacheWrite,
				total: usageTotals.input + usageTotals.output + usageTotals.cacheRead + usageTotals.cacheWrite,
			},
			cost: usageTotals.cost,
			contextUsage: this.getContextUsage(),
		};
	}

	/**
	 * Render the /usage output: per-turn token/cost split plus session totals.
	 * Rebuilds from persisted entries (so resurrected/resumed sessions are accurate)
	 * but keeps the live in-memory tracker accumulated during this session.
	 */
	renderUsageCommand(): string {
		const tracker = this._ensureSessionUsage();
		const totals = tracker.getTotals();
		const totalTokens = totals.input + totals.output + totals.cacheRead + totals.cacheWrite;
		return formatUsageTable(tracker.turns, totals, tracker.turnCount, totalTokens);
	}

	/**
	 * Render the /cost output: estimated session cost (reusing the ai package's
	 * own per-model attribution) or a token summary when cost config is missing.
	 */
	renderCostCommand(): string {
		const tracker = this._ensureSessionUsage();
		const totals = tracker.getTotals();
		const perModel: CostBreakdownLine[] = tracker.getPerModel().map((entry) => ({
			key:
				entry.provider && entry.model ? `${entry.provider}/${entry.responseModel ?? entry.model}` : "tools/summary",
			cost: entry.cost,
			tokens: entry.input + entry.output + entry.cacheRead + entry.cacheWrite,
		}));
		return formatCostSummary(totals, perModel, totals.cost > 0);
	}

	/** Session usage totals (input/output/cache/cost) via the live tracker. */
	get sessionUsageTotals(): SessionUsageTracker {
		return this._ensureSessionUsage();
	}

	private _ensureSessionUsage(): SessionUsageTracker {
		// If this session was resumed from disk, the in-memory tracker has no
		// entries yet; rebuild it from persisted entries so /usage and /cost are
		// accurate from the first command. Rebuilding is idempotent and cheap.
		if (this._sessionUsage.turnCount === 0) {
			this._sessionUsage = SessionUsageTracker.fromEntries(this.sessionManager.getEntries());
		}
		return this._sessionUsage;
	}

	getContextUsage(): ContextUsage | undefined {
		const model = this.model;
		if (!model) return undefined;

		const contextWindow = model.contextWindow ?? 0;
		if (contextWindow <= 0) return undefined;

		// After compaction, the last assistant usage reflects pre-compaction context size.
		// We can only trust usage from an assistant that responded after the latest compaction.
		// If no such assistant exists, context token count is unknown until the next LLM response.
		const branchEntries = this.sessionManager.getBranch();
		const latestCompaction = getLatestCompactionEntry(branchEntries);

		if (latestCompaction) {
			// Check if there's a valid assistant usage after the compaction boundary
			const compactionIndex = branchEntries.lastIndexOf(latestCompaction);
			let hasPostCompactionUsage = false;
			for (let i = branchEntries.length - 1; i > compactionIndex; i--) {
				const entry = branchEntries[i];
				if (entry.type === "message" && entry.message.role === "assistant") {
					const assistant = entry.message;
					if (assistant.stopReason !== "aborted" && assistant.stopReason !== "error") {
						const contextTokens = calculateContextTokens(assistant.usage);
						if (contextTokens > 0) {
							hasPostCompactionUsage = true;
							break;
						}
					}
				}
			}

			if (!hasPostCompactionUsage) {
				return { tokens: null, contextWindow, percent: null };
			}
		}

		const estimate = estimateContextTokens(this.messages);
		const percent = (estimate.tokens / contextWindow) * 100;

		return {
			tokens: estimate.tokens,
			contextWindow,
			percent,
		};
	}

	/**
	 * Export session to HTML.
	 * @param outputPath Optional output path (defaults to session directory)
	 * @returns Path to exported file
	 */
	async exportToHtml(outputPath?: string): Promise<string> {
		const configuredThemeName = this.settingsManager.getTheme();
		const themeName = configuredThemeName && getThemeByName(configuredThemeName) ? configuredThemeName : undefined;

		// Create tool renderer if we have an extension runner (for custom tool HTML rendering)
		const toolRenderer: ToolHtmlRenderer = createToolHtmlRenderer({
			getToolDefinition: (name) => this.getToolDefinition(name),
			theme,
			cwd: this.sessionManager.getCwd(),
		});

		return await exportSessionToHtml(this.sessionManager, this.state, {
			outputPath,
			themeName,
			toolRenderer,
		});
	}

	/**
	 * Export the current session branch to a JSONL file.
	 * Writes the session header followed by all entries on the current branch path.
	 * @param outputPath Target file path. If omitted, generates a timestamped file in cwd.
	 * @returns The resolved output file path.
	 */
	exportToJsonl(outputPath?: string): string {
		const filePath = resolvePath(
			outputPath ?? `session-${new Date().toISOString().replace(/[:.]/g, "-")}.jsonl`,
			process.cwd(),
		);
		const dir = dirname(filePath);
		if (!existsSync(dir)) {
			mkdirSync(dir, { recursive: true });
		}

		const header: SessionHeader = {
			type: "session",
			version: CURRENT_SESSION_VERSION,
			id: this.sessionManager.getSessionId(),
			timestamp: new Date().toISOString(),
			cwd: this.sessionManager.getCwd(),
		};

		const branchEntries = this.sessionManager.getBranch();
		const lines = [JSON.stringify(header)];

		// Re-chain parentIds to form a linear sequence
		let prevId: string | null = null;
		for (const entry of branchEntries) {
			const linear = { ...entry, parentId: prevId };
			lines.push(JSON.stringify(linear));
			prevId = entry.id;
		}

		writeFileSync(filePath, `${lines.join("\n")}\n`);
		return filePath;
	}

	// =========================================================================
	// Goal tracking
	// =========================================================================

	/** The agent-declared goal for this session, restored from the session log. */
	getGoal(): GoalRecord | undefined {
		for (const entry of this.sessionManager.getBranch().slice().reverse()) {
			if (entry.type !== "custom" || entry.customType !== GOAL_SESSION_ENTRY) continue;
			return isGoalRecord(entry.data) ? entry.data : undefined;
		}
		return undefined;
	}

	private persistGoal(goal: GoalRecord | undefined): void {
		if (goal) {
			this.sessionManager.appendCustomEntry(GOAL_SESSION_ENTRY, goal);
			return;
		}
		this.sessionManager.appendCustomEntry(GOAL_SESSION_ENTRY, null);
	}

	// Utilities
	// =========================================================================

	/**
	 * Get text content of last assistant message.
	 * Useful for /copy command.
	 * @returns Text content, or undefined if no assistant message exists
	 */
	getLastAssistantText(): string | undefined {
		const lastAssistant = this.messages
			.slice()
			.reverse()
			.find((m) => {
				if (m.role !== "assistant") return false;
				const msg = m as AssistantMessage;
				// Skip aborted messages with no content
				if (msg.stopReason === "aborted" && msg.content.length === 0) return false;
				return true;
			});

		if (!lastAssistant) return undefined;

		let text = "";
		for (const content of (lastAssistant as AssistantMessage).content) {
			if (content.type === "text") {
				text += content.text;
			}
		}

		return text.trim() || undefined;
	}

	// =========================================================================
	// Extension System
	// =========================================================================

	createReplacedSessionContext(): ReplacedSessionContext {
		const context = Object.defineProperties(
			{},
			Object.getOwnPropertyDescriptors(this._extensionRunner.createCommandContext()),
		) as ReplacedSessionContext;
		context.sendMessage = (message, options) => this.sendCustomMessage(message, options);
		context.sendUserMessage = (content, options) => this.sendUserMessage(content, options);
		return context;
	}

	/**
	 * Check if extensions have handlers for a specific event type.
	 */
	hasExtensionHandlers(eventType: string): boolean {
		return this._extensionRunner.hasHandlers(eventType);
	}

	/**
	 * Get the extension runner (for setting UI context and error handlers).
	 */
	get extensionRunner(): ExtensionRunner {
		return this._extensionRunner;
	}
}
