import { mkdtempSync, rmSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { loadNativeBinding, resetNativeBindingCache } from "../src/index.ts";

afterEach(() => {
	delete process.env.PORCUPINE_DISABLE_NATIVE;
	resetNativeBindingCache();
});

describe("@porcupineai/native parity and fallback", () => {
	it("returns null when PORCUPINE_DISABLE_NATIVE=1", () => {
		process.env.PORCUPINE_DISABLE_NATIVE = "1";
		resetNativeBindingCache();
		expect(loadNativeBinding()).toBeNull();
	});

	it("matches expected behavior for TUI width, fuzzy, diff, find, grep, and session listing when native binary is present", () => {
		resetNativeBindingCache();
		const native = loadNativeBinding();
		if (!native) {
			// Skip parity assertions only when running without a compiled .node binary
			return;
		}

		// 1. ANSI stripping & visible width
		expect(native.stripTerminalSequences("\x1b[38;2;255;122;51mPORCUPINE\x1b[0m")).toBe("PORCUPINE");
		expect(native.visibleWidthFast("hello")).toBe(5);
		expect(native.visibleWidthFast("\x1b[31mhi\x1b[0m")).toBe(2);

		// 2. Fuzzy match & filter ordering
		const exact = native.fuzzyMatch("abc", "abc");
		const miss = native.fuzzyMatch("xyz", "abc");
		expect(exact.matches).toBe(true);
		expect(miss.matches).toBe(false);
		const indices = native.fuzzyFilterIndices(["src/zebra.ts", "src/app.ts", "README.md"], "app");
		expect(indices).toContain(1);

		// 3. Line diff generation
		const diff = native.generateDiffString("a\nb\nc\n", "a\nB\nc\n", 2);
		expect(diff.diff).toContain("-2 b");
		expect(diff.diff).toContain("+2 B");
		expect(diff.firstChangedLine).toBe(2);

		// 4. findFiles, grepFiles, and listSessionFilesSorted on temp dir
		const dir = mkdtempSync(join(tmpdir(), "porcupine-native-parity-"));
		try {
			writeFileSync(join(dir, ".gitignore"), "ignored.txt\n");
			writeFileSync(join(dir, "alpha.ts"), "export const needle = 123;\n");
			writeFileSync(join(dir, "ignored.txt"), "needle in ignored file\n");

			const found = native.findFiles(dir, "*.ts", 50);
			expect(found).toContain("alpha.ts");
			expect(found).not.toContain("ignored.txt");

			const grep = native.grepFiles(dir, "needle", null, false, true, 0, 20, 200);
			expect(grep.matchCount).toBeGreaterThanOrEqual(1);
			expect(grep.lines.some((l) => l.includes("alpha.ts") && l.includes("123"))).toBe(true);
			expect(grep.lines.some((l) => l.includes("ignored.txt"))).toBe(false);

			const s1 = join(dir, "older.jsonl");
			const s2 = join(dir, "newer.jsonl");
			writeFileSync(s1, '{"type":"session"}\n');
			writeFileSync(s2, '{"type":"session"}\n');
			const now = Date.now() / 1000;
			utimesSync(s1, now - 60, now - 60);
			utimesSync(s2, now, now);

			const sorted = native.listSessionFilesSorted(dir);
			expect(sorted.map((s) => s.path)).toEqual([s2, s1]);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
