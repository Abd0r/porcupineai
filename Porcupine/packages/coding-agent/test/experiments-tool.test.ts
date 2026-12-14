import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { createExperimentsToolDefinition } from "../src/core/tools/experiments.ts";
import { createAllToolDefinitions, createCodingToolDefinitions } from "../src/core/tools/index.ts";
import { auditExperiment, compareExperimentRuns, ExperimentStore } from "../src/porcupine/experiment-store.ts";

describe("experiments ledger & tool", () => {
	it("creates experiments, logs multi-seed runs, compares against baseline, and audits rigor", async () => {
		const dir = mkdtempSync(join(tmpdir(), "porcupine-exp-test-"));
		try {
			const tool = createExperimentsToolDefinition(dir, { agentDir: dir });

			const created = await tool.execute(
				"c1",
				{
					action: "create",
					title: "Cosine LR Schedule Ablation",
					hypothesis: "Cosine decay improves validation accuracy by >= 1.5% over constant LR.",
					project: "llm-pretrain",
				},
				undefined,
				undefined,
				undefined as never,
			);
			const expId = created.details?.experimentId;
			expect(expId).toBe("cosine-lr-schedule-ablation");

			// Log 2 baseline seeds (clean git).
			await tool.execute(
				"c2",
				{
					action: "log_run",
					experimentId: expId,
					label: "constant-lr",
					isBaseline: true,
					seed: 42,
					gitCommit: "abc1234",
					gitDirty: false,
					command: "python train.py --lr-sched constant --seed 42",
					config: { lr: 0.001, schedule: "constant" },
					metrics: { accuracy: 0.84, loss: 0.42 },
				},
				undefined,
				undefined,
				undefined as never,
			);
			await tool.execute(
				"c3",
				{
					action: "log_run",
					experimentId: expId,
					label: "constant-lr",
					isBaseline: true,
					seed: 43,
					gitCommit: "abc1234",
					gitDirty: false,
					command: "python train.py --lr-sched constant --seed 43",
					config: { lr: 0.001, schedule: "constant" },
					metrics: { accuracy: 0.86, loss: 0.4 },
				},
				undefined,
				undefined,
				undefined as never,
			);

			// Log 1 candidate seed with a dirty tree to trigger audit findings.
			await tool.execute(
				"c4",
				{
					action: "log_run",
					experimentId: expId,
					label: "cosine-lr",
					seed: 42,
					gitCommit: "def5678",
					gitDirty: true,
					command: "python train.py --lr-sched cosine --seed 42",
					config: { lr: 0.001, schedule: "cosine" },
					metrics: { accuracy: 0.89, loss: 0.35 },
				},
				undefined,
				undefined,
				undefined as never,
			);

			const cmp = await tool.execute(
				"c5",
				{ action: "compare", experimentId: expId },
				undefined,
				undefined,
				undefined as never,
			);
			const cmpText = cmp.content[0]?.type === "text" ? cmp.content[0].text : "";
			expect(cmpText).toContain("constant-lr (baseline)");
			expect(cmpText).toContain("0.85 ± 0.0141");
			expect(cmpText).toContain("0.89 (+0.04)");

			const audit = await tool.execute(
				"c6",
				{ action: "audit", experimentId: expId },
				undefined,
				undefined,
				undefined as never,
			);
			const auditText = audit.content[0]?.type === "text" ? audit.content[0].text : "";
			expect(auditText).toContain("dirty_git_tree");
			expect(auditText).toContain("single_seed");
			expect(audit.details?.findingCount).toBe(2);

			const verdict = await tool.execute(
				"c7",
				{
					action: "verdict",
					experimentId: expId,
					status: "supported",
					notes: "Cosine decay beat baseline by +4.0% accuracy; needs second seed on clean commit.",
				},
				undefined,
				undefined,
				undefined as never,
			);
			expect(verdict.content[0]?.type === "text" ? verdict.content[0].text : "").toContain("supported");

			const removed = await tool.execute(
				"c8",
				{ action: "remove", experimentId: expId },
				undefined,
				undefined,
				undefined as never,
			);
			expect(removed.details?.removed).toBe(true);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("refuses secrets and passes audit when baseline, clean commits, commands, and >=2 seeds are present", () => {
		const dir = mkdtempSync(join(tmpdir(), "porcupine-exp-audit-"));
		try {
			const store = new ExperimentStore(dir);
			expect(() =>
				store.create({
					title: "Leaky test",
					hypothesis: "Use api_key=sk-12345 to benchmark",
				}),
			).toThrow(/secret|credential/i);

			const exp = store.create({
				title: "Clean Multi-Seed Benchmark",
				hypothesis: "Method B improves F1 over Method A.",
			});
			for (const seed of [1, 2]) {
				store.logRun(exp.id, {
					label: "method-a",
					isBaseline: true,
					seed,
					gitCommit: "111aaaa",
					gitDirty: false,
					command: `run --method a --seed ${seed}`,
					metrics: { f1: 0.7 + seed * 0.01 },
				});
				store.logRun(exp.id, {
					label: "method-b",
					seed,
					gitCommit: "222bbbb",
					gitDirty: false,
					command: `run --method b --seed ${seed}`,
					metrics: { f1: 0.8 + seed * 0.01 },
				});
			}

			const refreshed = store.get(exp.id);
			expect(refreshed).toBeDefined();
			expect(auditExperiment(refreshed!)).toEqual([]);
			expect(compareExperimentRuns(refreshed!)).toContain("+0.1");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("registers experiments in all-tools catalog (for capability_search) without inflating default coding tools", () => {
		const dir = mkdtempSync(join(tmpdir(), "porcupine-exp-reg-"));
		try {
			const allTools = createAllToolDefinitions(dir);
			expect(allTools.experiments).toBeDefined();
			expect(allTools.experiments.name).toBe("experiments");

			const codingToolNames = createCodingToolDefinitions(dir).map((t) => t.name);
			expect(codingToolNames).not.toContain("experiments");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
