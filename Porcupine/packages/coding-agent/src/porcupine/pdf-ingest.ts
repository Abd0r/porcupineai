/**
 * Structured academic PDF ingestion with page-anchored provenance ([p.N]).
 *
 * Uses Porcupine's bundled `pdfjs-dist` (zero new dependencies) to extract
 * clean page text, detected section headings, DOI/arXiv IDs, and bounded
 * page ranges or keyword-matched excerpts so long papers never flood context.
 */

import { existsSync, readFileSync } from "node:fs";
import { extractArxivId } from "./literature-research.ts";
import { normalizeDoi } from "./literature-store.ts";

export interface PdfPageExtract {
	page: number;
	text: string;
}

export interface PdfIngestResult {
	path: string;
	totalPages: number;
	extractedPages: number[];
	detectedDoi?: string;
	detectedArxivId?: string;
	headings: Array<{ page: number; heading: string }>;
	pages: PdfPageExtract[];
	truncated: boolean;
}

const DEFAULT_MAX_OUTPUT_CHARS = 14_000;
const DOI_INLINE_RE = /\b(10\.\d{4,9}\/[^\s"<>\]).,;]+)/;
const HEADING_RE =
	/^(?:abstract|introduction|background|related work|methods?|methodology|experiments?|results?|discussion|limitations?|conclusion|references|\d+(?:\.\d+)*\.?\s+[A-Z][^\n]{2,70})$/i;

/** Parse page range strings like "1-3", "1,4,7-9" into 1-based sorted unique page indices. */
export function parsePageRange(spec: string | undefined, totalPages: number): number[] {
	if (!spec?.trim()) {
		const end = Math.min(totalPages, 6);
		return Array.from({ length: end }, (_, i) => i + 1);
	}
	const pages = new Set<number>();
	for (const part of spec.split(",")) {
		const trimmed = part.trim();
		if (!trimmed) continue;
		const range = trimmed.match(/^(\d+)\s*-\s*(\d+)$/);
		if (range) {
			const start = Math.max(1, Number(range[1]));
			const end = Math.min(totalPages, Number(range[2]));
			for (let p = start; p <= end; p++) pages.add(p);
		} else if (/^\d+$/.test(trimmed)) {
			const p = Number(trimmed);
			if (p >= 1 && p <= totalPages) pages.add(p);
		}
	}
	return [...pages].sort((a, b) => a - b);
}

/**
 * Extract page-anchored text, headings, and identifiers from a local PDF file.
 */
export async function ingestPdfPaper(
	pdfPath: string,
	options: { pages?: string; query?: string; maxChars?: number } = {},
): Promise<PdfIngestResult> {
	if (!existsSync(pdfPath)) {
		throw new Error(`PDF file not found: ${pdfPath}`);
	}

	const bytes = new Uint8Array(readFileSync(pdfPath));
	const pdfjs = (await import("pdfjs-dist/legacy/build/pdf.mjs")) as unknown as {
		getDocument: (src: {
			data: Uint8Array;
			useSystemFonts?: boolean;
			disableFontFace?: boolean;
			verbosity?: number;
		}) => {
			promise: Promise<{
				numPages: number;
				getPage: (n: number) => Promise<{
					getTextContent: () => Promise<{ items: Array<{ str?: string; hasEOL?: boolean }> }>;
				}>;
				destroy?: () => Promise<void>;
			}>;
		};
	};

	const doc = await pdfjs.getDocument({
		data: bytes,
		useSystemFonts: true,
		disableFontFace: true,
		verbosity: 0,
	}).promise;

	try {
		const totalPages = doc.numPages;
		const targetPages = options.query
			? Array.from({ length: totalPages }, (_, i) => i + 1)
			: parsePageRange(options.pages, totalPages);
		const maxChars = options.maxChars ?? DEFAULT_MAX_OUTPUT_CHARS;
		const queryLower = options.query?.trim().toLowerCase();

		const pages: PdfPageExtract[] = [];
		const headings: Array<{ page: number; heading: string }> = [];
		let detectedDoi: string | undefined;
		let detectedArxivId: string | undefined;
		let usedChars = 0;
		let truncated = false;

		for (const pageNum of targetPages) {
			const page = await doc.getPage(pageNum);
			const content = await page.getTextContent();
			let pageText = "";
			for (const item of content.items) {
				if (typeof item.str === "string") {
					pageText += item.str;
					pageText += item.hasEOL ? "\n" : " ";
				}
			}
			pageText = pageText
				.replace(/[ \t]+\n/g, "\n")
				.replace(/\n{3,}/g, "\n\n")
				.trim();

			if (pageNum === 1) {
				const doiMatch = pageText.match(DOI_INLINE_RE);
				if (doiMatch) detectedDoi = normalizeDoi(doiMatch[1]);
				detectedArxivId = extractArxivId(pageText);
			}

			for (const line of pageText.split("\n")) {
				const clean = line.trim();
				if (clean.length >= 4 && clean.length <= 80 && HEADING_RE.test(clean) && headings.length < 30) {
					headings.push({ page: pageNum, heading: clean });
				}
			}

			if (queryLower && !pageText.toLowerCase().includes(queryLower)) {
				continue;
			}

			if (usedChars + pageText.length > maxChars) {
				const remaining = Math.max(0, maxChars - usedChars);
				if (remaining > 200) {
					pages.push({
						page: pageNum,
						text: `${pageText.slice(0, remaining).trimEnd()}\n… [page ${pageNum} truncated]`,
					});
				}
				truncated = true;
				break;
			}

			pages.push({ page: pageNum, text: pageText });
			usedChars += pageText.length;
		}

		return {
			path: pdfPath,
			totalPages,
			extractedPages: pages.map((p) => p.page),
			detectedDoi,
			detectedArxivId,
			headings,
			pages,
			truncated,
		};
	} finally {
		await doc.destroy?.();
	}
}
