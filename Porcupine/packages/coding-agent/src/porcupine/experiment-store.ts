/**
 * Durable local experiment & hypothesis ledger for scientific research.
 *
 * Lives at <agentDir>/experiments/experiments.json. Uses atomic writes under
 * a directory lock so concurrent Porcupine processes cannot clobber updates,
 * and refuses to persist content that looks like secrets.
 */

import { randomUUID } from "node:crypto";
import { mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { lockDirSync } from "../core/sync-lock.ts";

export type ExperimentStatus = "planned" | "running" | "supported" | "refuted" | "inconclusive";

export type ExperimentConfigValue = string | number | boolean;

export interface ExperimentRun {
	runId: string;
	label?: string;
	timestamp: string;
	gitCommit?: string;
	gitDirty?: boolean;
	seed?: number;
	command?: string;
	config: Record<string, ExperimentConfigValue>;
	metrics: Record<string, number>;
	notes?: string;
	isBaseline?: boolean;
}

export interface ExperimentRecord {
	id: string;
	title: string;
	hypothesis: string;
	project?: string;
	status: ExperimentStatus;
	verdictNotes?: string;
	runs: ExperimentRun[];
	createdAt: string;
	updatedAt: string;
}

export interface ExperimentStoreData {
	version: 1;
	experiments: ExperimentRecord[];
}

export interface ExperimentAuditFinding {
	severity: "high" | "medium" | "info";
	code:
		| "no_runs"
		| "missing_baseline"
		| "dirty_git_tree"
		| "missing_git_commit"
		| "single_seed"
		| "missing_command"
		| "status_mismatch";
	message: string;
}

const SENSITIVE_PATTERN = /\b(password|api[_-]?key|token|secret|ssn|credit\s*card)\b/i;

function storePath(agentDir: string): string {
	return join(agentDir, "experiments", "experiments.json");
}

function readStore(agentDir: string): ExperimentStoreData {
	try {
		const raw = JSON.parse(readFileSync(storePath(agentDir), "utf8")) as ExperimentStoreData;
		if (!Array.isArray(raw.experiments)) throw new Error("invalid experiment store shape");
		return { version: 1, experiments: raw.experiments };
	} catch {
		return { version: 1, experiments: [] };
	}
}

function atomicWrite(path: string, content: string): void {
	mkdirSync(dirname(path), { recursive: true });
	const temporary = join(dirname(path), `.${randomUUID()}.tmp`);
	try {
		writeFileSync(temporary, content, { encoding: "utf8", mode: 0o600 });
		renameSync(temporary, path);
	} finally {
		try {
			rmSync(temporary, { force: true });
		} catch {
			// Best-effort cleanup after atomic rename.
		}
	}
}

function slugify(text: string): string {
	return text
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, "-")
		.replace(/^-+|-+$/g, "")
		.slice(0, 48);
}

export function hasSensitiveExperimentContent(text: string | undefined): boolean {
	return Boolean(text && SENSITIVE_PATTERN.test(text));
}

function assertCleanFields(fields: Array<string | undefined>): void {
	for (const value of fields) {
		if (hasSensitiveExperimentContent(value)) {
			throw new Error("Refusing to store experiment text that looks like a secret or credential.");
		}
	}
}

export class ExperimentStore {
	readonly agentDir: string;
	private data: ExperimentStoreData;

	constructor(agentDir: string) {
		this.agentDir = agentDir;
		this.data = readStore(agentDir);
	}

	private save(): void {
		atomicWrite(storePath(this.agentDir), `${JSON.stringify(this.data, null, 2)}\n`);
	}

	private mutate<T>(operation: () => T): T {
		const filePath = storePath(this.agentDir);
		const directory = dirname(filePath);
		mkdirSync(directory, { recursive: true });
		const release = lockDirSync(directory, {
			lockfilePath: join(directory, ".experiments.lock"),
			realpath: false,
			stale: 30_000,
		});
		try {
			this.data = readStore(this.agentDir);
			const result = operation();
			this.save();
			return result;
		} finally {
			release();
		}
	}

	list(filter?: { status?: ExperimentStatus; project?: string }): ExperimentRecord[] {
		this.data = readStore(this.agentDir);
		return this.data.experiments
			.filter((exp) => {
				if (filter?.status && exp.status !== filter.status) return false;
				if (filter?.project && exp.project !== filter.project) return false;
				return true;
			})
			.sort((a, b) => b.updatedAt.localeCompare(a.updatedAt));
	}

	get(id: string): ExperimentRecord | undefined {
		this.data = readStore(this.agentDir);
		return this.data.experiments.find((exp) => exp.id === id);
	}

	create(input: { title: string; hypothesis: string; project?: string }): ExperimentRecord {
		const title = input.title.trim();
		const hypothesis = input.hypothesis.trim();
		if (!title) throw new Error("Experiment title is required.");
		if (!hypothesis) throw new Error("Experiment hypothesis is required.");
		assertCleanFields([title, hypothesis, input.project]);

		return this.mutate(() => {
			const now = new Date().toISOString();
			const baseId = slugify(title) || "experiment";
			let id = baseId;
			let suffix = 2;
			while (this.data.experiments.some((exp) => exp.id === id)) {
				id = `${baseId}-${suffix++}`;
			}
			const record: ExperimentRecord = {
				id,
				title,
				hypothesis,
				project: input.project?.trim() || undefined,
				status: "planned",
				runs: [],
				createdAt: now,
				updatedAt: now,
			};
			this.data.experiments.push(record);
			return record;
		});
	}

	logRun(
		experimentId: string,
		input: {
			label?: string;
			gitCommit?: string;
			gitDirty?: boolean;
			seed?: number;
			command?: string;
			config?: Record<string, ExperimentConfigValue>;
			metrics: Record<string, number>;
			notes?: string;
			isBaseline?: boolean;
		},
	): { experiment: ExperimentRecord; run: ExperimentRun } {
		const metricEntries = Object.entries(input.metrics).filter(([, v]) => Number.isFinite(v));
		if (metricEntries.length === 0) {
			throw new Error("At least one finite numeric metric is required to log a run.");
		}
		assertCleanFields([
			input.label,
			input.command,
			input.notes,
			...Object.values(input.config ?? {}).map((v) => String(v)),
		]);

		return this.mutate(() => {
			const exp = this.data.experiments.find((e) => e.id === experimentId);
			if (!exp) throw new Error(`Experiment not found: ${experimentId}`);

			const now = new Date().toISOString();
			const runNum = exp.runs.length + 1;
			const run: ExperimentRun = {
				runId: `run-${String(runNum).padStart(3, "0")}`,
				label: input.label?.trim() || undefined,
				timestamp: now,
				gitCommit: input.gitCommit?.trim() || undefined,
				gitDirty: input.gitDirty,
				seed: typeof input.seed === "number" && Number.isFinite(input.seed) ? input.seed : undefined,
				command: input.command?.trim() || undefined,
				config: input.config ? { ...input.config } : {},
				metrics: Object.fromEntries(metricEntries),
				notes: input.notes?.trim() || undefined,
				isBaseline: input.isBaseline || undefined,
			};

			exp.runs.push(run);
			if (exp.status === "planned") {
				exp.status = "running";
			}
			exp.updatedAt = now;
			return { experiment: exp, run };
		});
	}

	setVerdict(experimentId: string, status: ExperimentStatus, notes?: string): ExperimentRecord {
		assertCleanFields([notes]);
		return this.mutate(() => {
			const exp = this.data.experiments.find((e) => e.id === experimentId);
			if (!exp) throw new Error(`Experiment not found: ${experimentId}`);
			exp.status = status;
			if (notes !== undefined) {
				exp.verdictNotes = notes.trim() || undefined;
			}
			exp.updatedAt = new Date().toISOString();
			return exp;
		});
	}

	remove(experimentId: string): boolean {
		return this.mutate(() => {
			const before = this.data.experiments.length;
			this.data.experiments = this.data.experiments.filter((e) => e.id !== experimentId);
			return this.data.experiments.length < before;
		});
	}
}

function configGroupKey(run: ExperimentRun): string {
	if (run.label) return run.label;
	const entries = Object.entries(run.config).sort(([a], [b]) => a.localeCompare(b));
	if (entries.length === 0) return run.isBaseline ? "baseline" : run.runId;
	return entries.map(([k, v]) => `${k}=${v}`).join(", ");
}

function meanAndStd(values: number[]): { mean: number; std: number } {
	const mean = values.reduce((acc, v) => acc + v, 0) / values.length;
	if (values.length <= 1) return { mean, std: 0 };
	const variance = values.reduce((acc, v) => acc + (v - mean) ** 2, 0) / (values.length - 1);
	return { mean, std: Math.sqrt(variance) };
}

function formatNum(value: number): string {
	if (Number.isInteger(value)) return String(value);
	return Math.abs(value) >= 100 ? value.toFixed(2) : value.toFixed(4).replace(/0+$/, "").replace(/\.$/, "");
}

/**
 * Audit an experiment for common reproducibility & rigor gaps.
 */
export function auditExperiment(exp: ExperimentRecord): ExperimentAuditFinding[] {
	const findings: ExperimentAuditFinding[] = [];
	if (exp.runs.length === 0) {
		findings.push({
			severity: "high",
			code: "no_runs",
			message: "No runs recorded yet. Log at least one baseline and one candidate run.",
		});
		return findings;
	}

	const baselines = exp.runs.filter((r) => r.isBaseline);
	if (baselines.length === 0) {
		findings.push({
			severity: "high",
			code: "missing_baseline",
			message: "No run is marked as baseline (isBaseline: true). Mark a baseline run before claiming gains.",
		});
	}

	const dirtyRuns = exp.runs.filter((r) => r.gitDirty === true);
	if (dirtyRuns.length > 0) {
		findings.push({
			severity: "high",
			code: "dirty_git_tree",
			message: `${dirtyRuns.length} run(s) (${dirtyRuns.map((r) => r.runId).join(", ")}) executed with uncommitted git changes.`,
		});
	}

	const missingCommit = exp.runs.filter((r) => !r.gitCommit);
	if (missingCommit.length > 0) {
		findings.push({
			severity: "medium",
			code: "missing_git_commit",
			message: `${missingCommit.length} run(s) lack a gitCommit hash for code provenance.`,
		});
	}

	const missingCmd = exp.runs.filter((r) => !r.command);
	if (missingCmd.length > 0) {
		findings.push({
			severity: "medium",
			code: "missing_command",
			message: `${missingCmd.length} run(s) lack a reproduction command.`,
		});
	}

	// Group runs by variant label/config to check multi-seed coverage.
	const groups = new Map<string, Set<number>>();
	for (const run of exp.runs) {
		const key = configGroupKey(run);
		const seeds = groups.get(key) ?? new Set<number>();
		if (run.seed !== undefined) seeds.add(run.seed);
		groups.set(key, seeds);
	}
	const singleSeedGroups = [...groups.entries()].filter(([, seeds]) => seeds.size < 2).map(([k]) => k);
	if (singleSeedGroups.length > 0) {
		findings.push({
			severity: "medium",
			code: "single_seed",
			message: `Variant(s) with <2 distinct seeds (no variance estimate): ${singleSeedGroups.join(", ")}.`,
		});
	}

	if ((exp.status === "supported" || exp.status === "refuted") && exp.runs.length < 2) {
		findings.push({
			severity: "info",
			code: "status_mismatch",
			message: `Experiment marked "${exp.status}" with only ${exp.runs.length} run recorded.`,
		});
	}

	return findings;
}

/**
 * Produce a Markdown comparison table across variants (aggregating multi-seed
 * runs as mean ± std and computing deltas against the baseline variant).
 */
export function compareExperimentRuns(exp: ExperimentRecord): string {
	if (exp.runs.length === 0) {
		return `Experiment "${exp.title}" (${exp.id}) has no runs yet.`;
	}

	const metricNames = [...new Set(exp.runs.flatMap((r) => Object.keys(r.metrics)))].sort();
	const groups = new Map<string, ExperimentRun[]>();
	for (const run of exp.runs) {
		const key = configGroupKey(run);
		const list = groups.get(key) ?? [];
		list.push(run);
		groups.set(key, list);
	}

	// Find baseline means per metric.
	const baselineEntry = [...groups.entries()].find(([, runs]) => runs.some((r) => r.isBaseline));
	const baselineMeans = new Map<string, number>();
	if (baselineEntry) {
		for (const metric of metricNames) {
			const vals = baselineEntry[1].map((r) => r.metrics[metric]).filter((v): v is number => v !== undefined);
			if (vals.length > 0) baselineMeans.set(metric, meanAndStd(vals).mean);
		}
	}

	const lines: string[] = [
		`### ${exp.title} (\`${exp.id}\`)`,
		`**Hypothesis:** ${exp.hypothesis}`,
		`**Status:** ${exp.status} · **Runs:** ${exp.runs.length}`,
		"",
		`| Variant | n | Seeds | Git | ${metricNames.join(" | ")} |`,
		`| --- | ---: | --- | --- | ${metricNames.map(() => "---:").join(" | ")} |`,
	];

	for (const [variant, runs] of groups.entries()) {
		const isBase = runs.some((r) => r.isBaseline);
		const label = isBase ? `${variant} (baseline)` : variant;
		const seeds = [...new Set(runs.map((r) => r.seed).filter((s): s is number => s !== undefined))];
		const seedText = seeds.length > 0 ? seeds.join(",") : "—";
		const commits = [...new Set(runs.map((r) => (r.gitCommit ? `${r.gitCommit}${r.gitDirty ? "*" : ""}` : "—")))];
		const gitText = commits.join(",");

		const metricCells = metricNames.map((metric) => {
			const vals = runs.map((r) => r.metrics[metric]).filter((v): v is number => v !== undefined);
			if (vals.length === 0) return "—";
			const { mean, std } = meanAndStd(vals);
			let cell = vals.length > 1 ? `${formatNum(mean)} ± ${formatNum(std)}` : formatNum(mean);
			const baseMean = baselineMeans.get(metric);
			if (!isBase && baseMean !== undefined) {
				const delta = mean - baseMean;
				const sign = delta >= 0 ? "+" : "";
				cell += ` (${sign}${formatNum(delta)})`;
			}
			return cell;
		});

		lines.push(`| ${label} | ${runs.length} | ${seedText} | ${gitText} | ${metricCells.join(" | ")} |`);
	}

	return lines.join("\n");
}
