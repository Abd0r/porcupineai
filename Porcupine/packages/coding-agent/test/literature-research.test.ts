import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import { createLiteratureTool } from "../src/core/tools/literature.ts";
import { formatBibtex, snowballCitations, verifyCitation } from "../src/porcupine/literature-research.ts";
import { LiteratureStore } from "../src/porcupine/literature-store.ts";
import { ingestPdfPaper, parsePageRange } from "../src/porcupine/pdf-ingest.ts";

/** Build a tiny valid 1-page PDF containing the supplied ASCII text. */
function makeMinimalPdf(text: string): Buffer {
	const safe = text.replace(/[()\\]/g, "\\$&");
	const stream = `BT /F1 12 Tf 72 720 Td (${safe}) Tj ET`;
	const objects = [
		"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
		"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
		"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R /Resources << /Font << /F1 5 0 R >> >> >>\nendobj\n",
		`4 0 obj\n<< /Length ${stream.length} >>\nstream\n${stream}\nendstream\nendobj\n`,
		"5 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n",
	];
	let body = "%PDF-1.4\n";
	const offsets = [0];
	for (const obj of objects) {
		offsets.push(Buffer.byteLength(body, "latin1"));
		body += obj;
	}
	const xrefPos = Buffer.byteLength(body, "latin1");
	body += `xref\n0 ${objects.length + 1}\n0000000000 65535 f \n`;
	for (let i = 1; i <= objects.length; i++) {
		body += `${String(offsets[i]).padStart(10, "0")} 00000 n \n`;
	}
	body += `trailer\n<< /Size ${objects.length + 1} /Root 1 0 R >>\nstartxref\n${xrefPos}\n%%EOF\n`;
	return Buffer.from(body, "latin1");
}

afterEach(() => {
	vi.restoreAllMocks();
});

describe("research literature engine", () => {
	it("respects offline mode cleanly for verifyCitation and snowballCitations", async () => {
		const verify = await verifyCitation({ doi: "10.48550/arXiv.1706.03762" });
		expect(verify.status).toBe("offline");
		const snow = await snowballCitations({ doi: "10.48550/arXiv.1706.03762" });
		expect(snow.status).toBe("offline");
	});

	it("verifies citations against OpenAlex and catches year/title discrepancies", async () => {
		vi.stubEnv("PI_OFFLINE", undefined);
		vi.spyOn(globalThis, "fetch").mockImplementation(
			async () =>
				new Response(
					JSON.stringify({
						id: "https://openalex.org/W2963403868",
						display_name: "Attention Is All You Need",
						publication_year: 2017,
						doi: "https://doi.org/10.48550/arXiv.1706.03762",
						cited_by_count: 140000,
						authorships: [{ author: { display_name: "Ashish Vaswani" } }],
						primary_location: { source: { display_name: "NeurIPS" } },
					}),
					{ status: 200, headers: { "content-type": "application/json" } },
				),
		);

		const ok = await verifyCitation({
			doi: "10.48550/arXiv.1706.03762",
			title: "Attention Is All You Need",
			authors: ["Ashish Vaswani"],
			year: 2017,
		});
		expect(ok.status).toBe("verified");
		expect(ok.source).toBe("openalex");
		expect(ok.authoritative?.citationCount).toBe(140000);

		const bad = await verifyCitation({
			doi: "10.48550/arXiv.1706.03762",
			title: "Attention Is All You Need",
			year: 2021,
		});
		expect(bad.status).toBe("mismatch");
		expect(bad.diffs.some((d) => d.includes("year mismatch"))).toBe(true);
	});

	it("snowballs cited_by and references from OpenAlex", async () => {
		vi.stubEnv("PI_OFFLINE", undefined);
		vi.spyOn(globalThis, "fetch").mockImplementation(async (url) => {
			const u = String(url);
			if (u.includes("/works/https://doi.org/")) {
				return new Response(
					JSON.stringify({
						id: "https://openalex.org/W1",
						display_name: "Seed Paper",
						publication_year: 2022,
						referenced_works: ["https://openalex.org/W0"],
					}),
					{ status: 200 },
				);
			}
			if (u.includes("cites:W1")) {
				return new Response(
					JSON.stringify({
						results: [
							{
								id: "https://openalex.org/W2",
								display_name: "Follow-up Study",
								publication_year: 2024,
								cited_by_count: 55,
							},
						],
					}),
					{ status: 200 },
				);
			}
			return new Response(
				JSON.stringify({
					results: [
						{
							id: "https://openalex.org/W0",
							display_name: "Foundational Prior Work",
							publication_year: 2019,
							cited_by_count: 500,
						},
					],
				}),
				{ status: 200 },
			);
		});

		const res = await snowballCitations({ doi: "10.1000/seed", direction: "both", limit: 5 });
		expect(res.status).toBe("ok");
		expect(res.papers.map((p) => `${p.relation}:${p.title}`)).toEqual([
			"cited_by:Follow-up Study",
			"reference:Foundational Prior Work",
		]);
	});

	it("exports escaped, collision-free BibTeX from LiteratureStore", () => {
		const dir = mkdtempSync(join(tmpdir(), "porcupine-lit-bib-"));
		try {
			const store = new LiteratureStore(dir);
			store.add({
				title: "Fast & Clean Transformers",
				authors: ["Jane Smith", "Alex Doe"],
				year: 2025,
				venue: "NeurIPS",
				doi: "10.1000/a",
			});
			store.add({
				title: "Fast & Clean Transformers Revisited",
				authors: ["Jane Smith"],
				year: 2025,
				venue: "arXiv",
				doi: "10.1000/b",
			});
			const bib = formatBibtex(store.list());
			expect(bib).toContain("smith2025fast,");
			expect(bib).toContain("smith2025fast_b,");
			expect(bib).toContain("@inproceedings{");
			expect(bib).toContain("@misc{");
			expect(bib).toContain("Fast \\& Clean Transformers");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("extracts page-anchored text and DOI from a real PDF using bundled pdfjs-dist", async () => {
		const dir = mkdtempSync(join(tmpdir(), "porcupine-pdf-ingest-"));
		try {
			const pdfPath = join(dir, "paper.pdf");
			writeFileSync(pdfPath, makeMinimalPdf("Abstract: Table 2 shows 91.4% accuracy doi 10.1000/test123"));
			expect(parsePageRange("1-3,5", 10)).toEqual([1, 2, 3, 5]);

			const extracted = await ingestPdfPaper(pdfPath, { query: "Table 2" });
			expect(extracted.totalPages).toBe(1);
			expect(extracted.extractedPages).toEqual([1]);
			expect(extracted.detectedDoi).toBe("10.1000/test123");
			expect(extracted.pages[0]?.text).toContain("91.4%");

			// Also verify through the literature tool action=ingest_pdf & action=bibtex
			const tool = createLiteratureTool({ agentDir: dir });
			const out = await tool.execute("c1", { action: "ingest_pdf", pdfPath, query: "91.4%" });
			const text = (out.content[0] as { text: string }).text;
			expect(text).toContain("[p.1]");
			expect(text).toContain("10.1000/test123");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
