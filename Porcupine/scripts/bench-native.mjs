import { readFileSync } from "node:fs";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, "..");

const { resetNativeBindingCache, loadNativeBinding } = await import("@porcupineai/native");
const { visibleWidth, stripTerminalSequences, truncateToWidth, fuzzyFilter } = await import("@porcupineai/tui");
const { generateDiffString } = await import("../packages/coding-agent/dist/core/tools/edit-diff.js");

function bench(label, iterations, fn) {
	// Warmup
	fn();
	const start = performance.now();
	for (let i = 0; i < iterations; i++) {
		fn();
	}
	const elapsed = performance.now() - start;
	return { label, elapsedMs: elapsed, perOpMs: elapsed / iterations };
}

// 1. Prepare realistic workloads
const ansiLines = Array.from(
	{ length: 2000 },
	(_, i) =>
		`\x1b[38;5;114mpackages/coding-agent/src/core/file-${i}.ts\x1b[0m:\x1b[33m${i + 1}\x1b[0m: \x1b[1mexport async function\x1b[0m handleRequest(req, res) { return true; }\t// comment`,
);

const fileList = Array.from(
	{ length: 3000 },
	(_, i) => `packages/coding-agent/src/modes/interactive/components/item-${i % 100}-handler-${i}.ts`,
);

const baseDoc = Array.from({ length: 2000 }, (_, i) => `const value_${i} = computeStep(${i}, "porcupine");`).join("\n");
const editedDoc = baseDoc
	.replace('const value_42 = computeStep(42, "porcupine");', 'const value_42 = computeStepFast(42, "porcupine-rs");')
	.replace('const value_1500 = computeStep(1500, "porcupine");', 'const value_1500 = computeStepFast(1500, "porcupine-rs");');

const largeSessionPath = path.join(repoRoot, "packages/coding-agent/test/fixtures/before-compaction.jsonl");
void largeSessionPath;

function runSuite(mode) {
	process.env.PORCUPINE_DISABLE_NATIVE = mode === "js" ? "1" : "0";
	resetNativeBindingCache();
	const active = loadNativeBinding() !== null;

	const results = [
		bench("tui.stripTerminalSequences (2000 ANSI lines)", 5, () => {
			let len = 0;
			for (const line of ansiLines) len += stripTerminalSequences(line).length;
			return len;
		}),
		bench("tui.visibleWidth (2000 ANSI+tab lines)", 5, () => {
			let sum = 0;
			for (const line of ansiLines) sum += visibleWidth(line);
			return sum;
		}),
		bench("tui.truncateToWidth (2000 ANSI+tab lines -> 80 cols)", 5, () => {
			let len = 0;
			for (const line of ansiLines) len += truncateToWidth(line, 80).length;
			return len;
		}),
		bench("tui.fuzzyFilter (3000 paths, 2 tokens)", 10, () => fuzzyFilter(fileList, "inter comp", (s) => s).length),
		bench("edit-diff.generateDiffString (2000-line file)", 10, () => generateDiffString(baseDoc, editedDoc, 4).diff.length),
	];

	return { mode, nativeActive: active, results };
}

const jsRun = runSuite("js");
const rsRun = runSuite("rust");

const native = loadNativeBinding();
let nativeFsStats = null;
if (native) {
	const findBench = bench("native.findFiles (*.ts across full monorepo)", 3, () =>
		native.findFiles(repoRoot, "*.ts", 2000).length,
	);
	const grepBench = bench("native.grepFiles ('SessionManager' across repo)", 3, () =>
		native.grepFiles(repoRoot, "SessionManager", "*.ts", false, true, 0, 100, 500).matchCount,
	);
	nativeFsStats = [findBench, grepBench];
}

console.log("\n=== Porcupine Native Rust vs Pure TypeScript Benchmark ===\n");
console.log(`${"Benchmark".padEnd(48)} | ${"JS (ms)".padStart(9)} | ${"Rust (ms)".padStart(9)} | ${"Speedup".padStart(8)}`);
console.log("-".repeat(84));
for (let i = 0; i < jsRun.results.length; i++) {
	const j = jsRun.results[i];
	const r = rsRun.results[i];
	const speedup = j.perOpMs / r.perOpMs;
	console.log(
		`${j.label.padEnd(48)} | ${j.perOpMs.toFixed(2).padStart(9)} | ${r.perOpMs.toFixed(2).padStart(9)} | ${(speedup.toFixed(2) + "x").padStart(8)}`,
	);
}

if (nativeFsStats) {
	console.log("\n=== In-Process Rust FS Engine (0 subprocess spawns) ===");
	for (const s of nativeFsStats) {
		console.log(`  ${s.label}: ${s.perOpMs.toFixed(2)} ms/op`);
	}
}
