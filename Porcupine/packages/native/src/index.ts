import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";

export interface FuzzyMatchNative {
	matches: boolean;
	score: number;
}

export interface GrepNativeResult {
	lines: string[];
	matchCount: number;
	matchLimitReached: boolean;
	linesTruncated: boolean;
}

export interface DiffNativeResult {
	diff: string;
	firstChangedLine?: number;
}

export interface SessionFileMeta {
	path: string;
	mtimeMs: number;
	sizeBytes: number;
}

export interface TruncatedFragmentNative {
	text: string;
	width: number;
}

export interface PorcupineNativeBinding {
	stripTerminalSequences(input: string): string;
	visibleWidthFast(input: string): number;
	truncateFragmentFast(input: string, maxWidth: number): TruncatedFragmentNative | null;
	fuzzyMatch(query: string, text: string): FuzzyMatchNative;
	fuzzyFilterIndices(texts: string[], query: string): number[];
	findFiles(root: string, pattern: string, limit: number): string[];
	grepFiles(
		root: string,
		pattern: string,
		glob: string | null | undefined,
		ignoreCase: boolean,
		literal: boolean,
		context: number,
		limit: number,
		maxLineLength: number,
	): GrepNativeResult;
	generateDiffString(oldContent: string, newContent: string, contextLines?: number): DiffNativeResult;
	compactSessionJsonlToJsonArray(content: string): string;
	listSessionFilesSorted(sessionDir: string): SessionFileMeta[];
}

let cachedBinding: PorcupineNativeBinding | null | undefined;

function getAddonCandidates(): string[] {
	const dir = path.dirname(fileURLToPath(import.meta.url));
	const pkgRoot = path.resolve(dir, "..");
	const triple = `${process.platform}-${process.arch}`;
	return [
		path.join(pkgRoot, "prebuilds", triple, "porcupine-native.node"),
		path.join(pkgRoot, `porcupine-native.${triple}.node`),
	];
}

/**
 * Lazily load the compiled Rust N-API binding if available and not disabled via
 * `PORCUPINE_DISABLE_NATIVE=1`. Returns `null` when unavailable so callers can
 * seamlessly fall back to pure TypeScript.
 */
export function loadNativeBinding(): PorcupineNativeBinding | null {
	if (process.env.PORCUPINE_DISABLE_NATIVE === "1") {
		return null;
	}
	if (cachedBinding !== undefined) {
		return cachedBinding;
	}

	const req = createRequire(import.meta.url);
	for (const candidate of getAddonCandidates()) {
		if (!existsSync(candidate)) continue;
		try {
			cachedBinding = req(candidate) as PorcupineNativeBinding;
			return cachedBinding;
		} catch {
			// Fall through to next candidate or pure-TS fallback
		}
	}

	cachedBinding = null;
	return null;
}

/** Reset cached binding (primarily for A/B tests and benchmarks). */
export function resetNativeBindingCache(): void {
	cachedBinding = undefined;
}
