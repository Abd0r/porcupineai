/**
 * Reproducible experiment & hypothesis ledger tool for scientific research.
 *
 * Tracks hypotheses, structured experiment runs (git commit, dirty flag, seed,
 * hyperparameters, numeric metrics, reproduction command), multi-seed comparison
 * tables, and automated reproducibility audits.
 *
 * Discoverable via capability_search (not loaded into Turn-0 defaultActiveToolNames)
 * so coding sessions pay zero Turn-0 token overhead.
 */

import { execFileSync } from "node:child_process";
import type { AgentTool } from "@porcupineai/agent-core";
import { Text } from "@porcupineai/tui";
import { type Static, Type } from "typebox";
import { getAgentDir } from "../../config.ts";
import { theme } from "../../modes/interactive/theme/theme.ts";
import {
	auditExperiment,
	compareExperimentRuns,
	type ExperimentConfigValue,
	type ExperimentRecord,
	type ExperimentStatus,
	ExperimentStore,
} from "../../porcupine/experiment-store.ts";
import type { ToolDefinition } from "../extensions/types.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

const experimentsSchema = Type.Object({
	action: Type.Union(
		[
			Type.Literal("create"),
			Type.Literal("log_run"),
			Type.Literal("list"),
			Type.Literal("show"),
			Type.Literal("compare"),
			Type.Literal("audit"),
			Type.Literal("verdict"),
			Type.Literal("remove"),
		],
		{ description: "create | log_run | list | show | compare | audit | verdict | remove" },
	),
	experimentId: Type.Optional(
		Type.String({ description: "Experiment id (log_run/show/compare/audit/verdict/remove)" }),
	),
	title: Type.Optional(Type.String({ description: "Short experiment title (create)" })),
	hypothesis: Type.Optional(Type.String({ description: "Falsifiable hypothesis being tested (create)" })),
	project: Type.Optional(Type.String({ description: "Optional project or study name (create/list)" })),
	status: Type.Optional(
		Type.Union(
			[
				Type.Literal("planned"),
				Type.Literal("running"),
				Type.Literal("supported"),
				Type.Literal("refuted"),
				Type.Literal("inconclusive"),
			],
			{ description: "planned | running | supported | refuted | inconclusive (verdict/list)" },
		),
	),
	label: Type.Optional(Type.String({ description: "Variant label for grouping multi-seed runs (log_run)" })),
	seed: Type.Optional(Type.Number({ description: "Random seed for this run (log_run)" })),
	command: Type.Optional(Type.String({ description: "Single command that reproduces this run (log_run)" })),
	config: Type.Optional(
		Type.Record(Type.String(), Type.Union([Type.String(), Type.Number(), Type.Boolean()]), {
			description: "Hyperparameters or config key-value pairs (log_run)",
		}),
	),
	metrics: Type.Optional(
		Type.Record(Type.String(), Type.Number(), {
			description: "Measured numeric metrics, e.g. { accuracy: 0.914, f1: 0.89 } (log_run)",
		}),
	),
	isBaseline: Type.Optional(Type.Boolean({ description: "Mark run as the reference baseline (log_run)" })),
	gitCommit: Type.Optional(Type.String({ description: "Override git commit hash (auto-detected if omitted)" })),
	gitDirty: Type.Optional(Type.Boolean({ description: "Override git dirty flag (auto-detected if omitted)" })),
	captureGit: Type.Optional(Type.Boolean({ description: "Auto-capture git commit & dirty status (default true)" })),
	notes: Type.Optional(Type.String({ description: "Run observation or verdict rationale (log_run/verdict)" })),
});

export type ExperimentsToolInput = Static<typeof experimentsSchema>;

export interface ExperimentsToolDetails {
	action: string;
	experimentId?: string;
	runId?: string;
	count?: number;
	findingCount?: number;
	removed?: boolean;
}

export interface ExperimentsToolOptions {
	/** Agent home (~/.porcupine/agent). Defaults to getAgentDir(). */
	agentDir?: string;
	/** Store override (tests). */
	store?: ExperimentStore;
}

function detectGitProvenance(cwd: string): { gitCommit?: string; gitDirty?: boolean } {
	try {
		const gitCommit = execFileSync("git", ["rev-parse", "--short", "HEAD"], {
			cwd,
			encoding: "utf8",
			stdio: ["ignore", "pipe", "ignore"],
			timeout: 3_000,
		}).trim();
		const statusOut = execFileSync("git", ["status", "--porcelain"], {
			cwd,
			encoding: "utf8",
			stdio: ["ignore", "pipe", "ignore"],
			timeout: 3_000,
		}).trim();
		return {
			gitCommit: gitCommit || undefined,
			gitDirty: statusOut.length > 0,
		};
	} catch {
		return {};
	}
}

function formatExperimentSummary(exp: ExperimentRecord): string {
	const lines = [
		`${exp.title}  (${exp.id})`,
		`  status: ${exp.status}  runs: ${exp.runs.length}${exp.project ? `  project: ${exp.project}` : ""}`,
		`  hypothesis: ${exp.hypothesis}`,
	];
	if (exp.verdictNotes) lines.push(`  verdict: ${exp.verdictNotes}`);
	for (const run of exp.runs) {
		const metricsText = Object.entries(run.metrics)
			.map(([k, v]) => `${k}=${v}`)
			.join(", ");
		const tags = [
			run.isBaseline ? "baseline" : undefined,
			run.label,
			run.seed !== undefined ? `seed=${run.seed}` : undefined,
			run.gitCommit ? `${run.gitCommit}${run.gitDirty ? "*" : ""}` : undefined,
		].filter(Boolean);
		lines.push(`  - ${run.runId}${tags.length > 0 ? ` [${tags.join(" · ")}]` : ""}: ${metricsText}`);
		if (run.command) lines.push(`      cmd: ${run.command}`);
		if (run.notes) lines.push(`      notes: ${run.notes}`);
	}
	lines.push(`  updated: ${exp.updatedAt}`);
	return lines.join("\n");
}

export function createExperimentsToolDefinition(
	cwd: string,
	options: ExperimentsToolOptions = {},
): ToolDefinition<typeof experimentsSchema, ExperimentsToolDetails> {
	const getStore = () => options.store ?? new ExperimentStore(options.agentDir ?? getAgentDir());

	return {
		name: "experiments",
		label: "experiments",
		description:
			"Reproducible experiment & hypothesis ledger: create hypotheses, log runs with auto-captured git commit/dirty provenance, seeds, config, and numeric metrics, compare multi-seed variants (mean ± std, deltas vs baseline), and audit reproducibility gaps.",
		promptSnippet:
			"Log and compare scientific experiments, ablations, benchmarks, and hypotheses with git commit provenance, multi-seed stats, and reproducibility audits.",
		promptGuidelines: [
			"Use `experiments` whenever running benchmarks, ablations, or hypothesis tests so every numeric claim is backed by a logged run with seed, command, and git provenance.",
			"Mark the reference run with `isBaseline: true` and run `action: 'audit'` before reporting final results.",
		],
		parameters: experimentsSchema,
		execute: async (_toolCallId, params) => {
			const store = getStore();
			switch (params.action) {
				case "create": {
					if (!params.title || !params.hypothesis) {
						return {
							content: [{ type: "text", text: "create requires both title and hypothesis." }],
							details: { action: "create" },
						};
					}
					const exp = store.create({
						title: params.title,
						hypothesis: params.hypothesis,
						project: params.project,
					});
					return {
						content: [{ type: "text", text: `Created experiment ${exp.id}\n${formatExperimentSummary(exp)}` }],
						details: { action: "create", experimentId: exp.id },
					};
				}

				case "log_run": {
					if (!params.experimentId) {
						return {
							content: [{ type: "text", text: "log_run requires experimentId." }],
							details: { action: "log_run" },
						};
					}
					if (!params.metrics || Object.keys(params.metrics).length === 0) {
						return {
							content: [{ type: "text", text: "log_run requires at least one numeric metric in metrics." }],
							details: { action: "log_run", experimentId: params.experimentId },
						};
					}
					const git =
						params.captureGit === false
							? {}
							: params.gitCommit === undefined && params.gitDirty === undefined
								? detectGitProvenance(cwd)
								: {};
					const { experiment, run } = store.logRun(params.experimentId, {
						label: params.label,
						gitCommit: params.gitCommit ?? git.gitCommit,
						gitDirty: params.gitDirty ?? git.gitDirty,
						seed: params.seed,
						command: params.command,
						config: params.config as Record<string, ExperimentConfigValue> | undefined,
						metrics: params.metrics,
						notes: params.notes,
						isBaseline: params.isBaseline,
					});
					const dirtyWarning = run.gitDirty ? " (WARNING: dirty git tree)" : "";
					return {
						content: [
							{
								type: "text",
								text: `Logged ${run.runId} on ${experiment.id}${dirtyWarning}\n${formatExperimentSummary(experiment)}`,
							},
						],
						details: { action: "log_run", experimentId: experiment.id, runId: run.runId },
					};
				}

				case "list": {
					const entries = store.list({
						status: params.status as ExperimentStatus | undefined,
						project: params.project,
					});
					if (entries.length === 0) {
						return {
							content: [{ type: "text", text: "No experiments recorded." }],
							details: { action: "list", count: 0 },
						};
					}
					const text = entries
						.map(
							(e) =>
								`- ${e.id} [${e.status}] (${e.runs.length} runs): ${e.title}${e.project ? ` · ${e.project}` : ""}`,
						)
						.join("\n");
					return {
						content: [{ type: "text", text }],
						details: { action: "list", count: entries.length },
					};
				}

				case "show": {
					if (!params.experimentId) {
						return {
							content: [{ type: "text", text: "show requires experimentId." }],
							details: { action: "show" },
						};
					}
					const exp = store.get(params.experimentId);
					if (!exp) {
						return {
							content: [{ type: "text", text: `Experiment not found: ${params.experimentId}` }],
							details: { action: "show", experimentId: params.experimentId },
						};
					}
					return {
						content: [{ type: "text", text: formatExperimentSummary(exp) }],
						details: { action: "show", experimentId: exp.id, count: exp.runs.length },
					};
				}

				case "compare": {
					if (!params.experimentId) {
						return {
							content: [{ type: "text", text: "compare requires experimentId." }],
							details: { action: "compare" },
						};
					}
					const exp = store.get(params.experimentId);
					if (!exp) {
						return {
							content: [{ type: "text", text: `Experiment not found: ${params.experimentId}` }],
							details: { action: "compare", experimentId: params.experimentId },
						};
					}
					return {
						content: [{ type: "text", text: compareExperimentRuns(exp) }],
						details: { action: "compare", experimentId: exp.id, count: exp.runs.length },
					};
				}

				case "audit": {
					if (!params.experimentId) {
						return {
							content: [{ type: "text", text: "audit requires experimentId." }],
							details: { action: "audit" },
						};
					}
					const exp = store.get(params.experimentId);
					if (!exp) {
						return {
							content: [{ type: "text", text: `Experiment not found: ${params.experimentId}` }],
							details: { action: "audit", experimentId: params.experimentId },
						};
					}
					const findings = auditExperiment(exp);
					if (findings.length === 0) {
						return {
							content: [
								{
									type: "text",
									text: `Reproducibility audit passed for ${exp.id}: baseline present, clean git commits, reproduction commands, and multi-seed coverage verified.`,
								},
							],
							details: { action: "audit", experimentId: exp.id, findingCount: 0 },
						};
					}
					const report = findings
						.map((f) => `- [${f.severity.toUpperCase()}] (${f.code}): ${f.message}`)
						.join("\n");
					return {
						content: [{ type: "text", text: `Audit findings for ${exp.id} (${findings.length}):\n${report}` }],
						details: { action: "audit", experimentId: exp.id, findingCount: findings.length },
					};
				}

				case "verdict": {
					if (!params.experimentId || !params.status) {
						return {
							content: [{ type: "text", text: "verdict requires experimentId and status." }],
							details: { action: "verdict" },
						};
					}
					const exp = store.setVerdict(params.experimentId, params.status, params.notes);
					return {
						content: [
							{
								type: "text",
								text: `Updated verdict for ${exp.id}: ${exp.status}\n${formatExperimentSummary(exp)}`,
							},
						],
						details: { action: "verdict", experimentId: exp.id },
					};
				}

				case "remove": {
					if (!params.experimentId) {
						return {
							content: [{ type: "text", text: "remove requires experimentId." }],
							details: { action: "remove" },
						};
					}
					const removed = store.remove(params.experimentId);
					return {
						content: [
							{
								type: "text",
								text: removed
									? `Removed experiment ${params.experimentId}.`
									: `Experiment not found: ${params.experimentId}`,
							},
						],
						details: { action: "remove", experimentId: params.experimentId, removed },
					};
				}
			}
		},
		renderCall: (args) => {
			const target = args.experimentId ?? args.title ?? "";
			const label = target ? `${args.action} ${target}` : args.action;
			return new Text(theme.fg("toolTitle", theme.bold(`experiments `)) + theme.fg("accent", label), 0, 0);
		},
		renderResult: (result) => {
			const first = result.content[0];
			const text = first && first.type === "text" ? first.text : "";
			const firstLine = text.split("\n")[0] ?? "";
			return new Text(theme.fg("muted", firstLine), 0, 0);
		},
	};
}

export function createExperimentsTool(
	cwd: string,
	options?: ExperimentsToolOptions,
): AgentTool<typeof experimentsSchema> {
	return wrapToolDefinition(createExperimentsToolDefinition(cwd, options));
}
