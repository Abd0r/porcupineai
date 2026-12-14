/**
 * Durable literature & references tool for scientific research.
 *
 * Records papers the agent finds during research (title, authors, year, venue,
 * DOI/URL, status, evidence grade, notes) in a local durable store under the
 * agent home. Deduplicates by DOI; refuses content that looks like secrets.
 * Read+write — the store is agent-owned research state, not project code.
 */

import type { AgentTool } from "@porcupineai/agent-core";
import { Text } from "@porcupineai/tui";
import { type Static, Type } from "typebox";
import { getAgentDir } from "../../config.ts";
import { theme } from "../../modes/interactive/theme/theme.ts";
import { formatBibtex, snowballCitations, verifyCitation } from "../../porcupine/literature-research.ts";
import { type LiteratureStatus, LiteratureStore } from "../../porcupine/literature-store.ts";
import { ingestPdfPaper } from "../../porcupine/pdf-ingest.ts";
import type { ToolDefinition } from "../extensions/types.ts";
import { wrapToolDefinition } from "./tool-definition-wrapper.ts";

const STATUSES: LiteratureStatus[] = ["to-read", "reading", "reviewed", "incorporated"];
const GRADES = ["A", "B", "C", "D"] as const;

const literatureSchema = Type.Object({
	action: Type.Union(
		[
			Type.Literal("add"),
			Type.Literal("list"),
			Type.Literal("search"),
			Type.Literal("show"),
			Type.Literal("update"),
			Type.Literal("remove"),
			Type.Literal("verify"),
			Type.Literal("snowball"),
			Type.Literal("bibtex"),
			Type.Literal("ingest_pdf"),
		],
		{ description: "add | list | search | show | update | remove | verify | snowball | bibtex | ingest_pdf" },
	),
	referenceId: Type.Optional(Type.String({ description: "Reference id (show/update/remove)" })),
	title: Type.Optional(Type.String({ description: "Paper or report title (add/update)" })),
	authors: Type.Optional(Type.Array(Type.String(), { description: "Author names (add/update)" })),
	year: Type.Optional(Type.Number({ description: "Publication year (add/update)" })),
	venue: Type.Optional(Type.String({ description: "Journal, conference, arXiv, or repository (add/update)" })),
	url: Type.Optional(Type.String({ description: "Resolvable URL (add/update)" })),
	doi: Type.Optional(Type.String({ description: "DOI, with or without https://doi.org/ prefix (add/update)" })),
	status: Type.Optional(
		Type.Union(
			[Type.Literal("to-read"), Type.Literal("reading"), Type.Literal("reviewed"), Type.Literal("incorporated")],
			{ description: "to-read | reading | reviewed | incorporated" },
		),
	),
	grade: Type.Optional(
		Type.Union([Type.Literal("A"), Type.Literal("B"), Type.Literal("C"), Type.Literal("D")], {
			description: "Evidence grade: A peer-reviewed/replicated, B single study, C preprint, D unverified",
		}),
	),
	notes: Type.Optional(Type.String({ description: "One-line takeaway or finding (add/update)" })),
	evidence: Type.Optional(Type.String({ description: "What the source actually shows (add/update)" })),
	query: Type.Optional(Type.String({ description: "Search query (search / ingest_pdf)" })),
	direction: Type.Optional(
		Type.Union([Type.Literal("references"), Type.Literal("cited_by"), Type.Literal("both")], {
			description: "Snowball direction (action=snowball)",
		}),
	),
	limit: Type.Optional(Type.Number({ description: "Max papers returned (action=snowball, default 10)" })),
	pdfPath: Type.Optional(Type.String({ description: "Local PDF file path (action=ingest_pdf)" })),
	pages: Type.Optional(Type.String({ description: "Page range e.g. '1-4' or '1,5-7' (action=ingest_pdf)" })),
});

export type LiteratureToolInput = Static<typeof literatureSchema>;

export interface LiteratureToolDetails {
	action: string;
	referenceId?: string;
	added?: boolean;
	removed?: boolean;
	count?: number;
}

export interface LiteratureToolOptions {
	/** Agent home (~/.porcupine/agent). Defaults to getAgentDir(). */
	agentDir?: string;
	/** Store override (tests). */
	store?: LiteratureStore;
}

function formatReference(entry: NonNullable<ReturnType<LiteratureStore["get"]>>): string {
	const lines = [
		`${entry.title}  (${entry.id})`,
		`  status: ${entry.status}${entry.grade ? `  grade: ${entry.grade}` : ""}`,
	];
	if (entry.authors.length > 0) lines.push(`  authors: ${entry.authors.join(", ")}`);
	const meta: string[] = [];
	if (entry.year) meta.push(String(entry.year));
	if (entry.venue) meta.push(entry.venue);
	if (meta.length > 0) lines.push(`  ${meta.join(" · ")}`);
	if (entry.doi) lines.push(`  doi: ${entry.doi}`);
	if (entry.url) lines.push(`  url: ${entry.url}`);
	if (entry.notes) lines.push(`  notes: ${entry.notes}`);
	if (entry.evidence) lines.push(`  evidence: ${entry.evidence}`);
	lines.push(`  updated: ${entry.updatedAt}`);
	return lines.join("\n");
}

function formatList(store: LiteratureStore): string {
	const entries = store.list();
	if (entries.length === 0) {
		return "No references yet. Record one with action=add (title + doi or url).";
	}
	const counts = STATUSES.map(
		(status) => `${status}:${entries.filter((entry) => entry.status === status).length}`,
	).join("  ");
	return `${counts}\n\n${entries.map((entry) => `• ${entry.id}  [${entry.status}]  ${entry.title}`).join("\n")}`;
}

function validateGrade(grade: unknown): grade is "A" | "B" | "C" | "D" {
	return typeof grade === "string" && (GRADES as readonly string[]).includes(grade);
}

export function createLiteratureToolDefinition(
	options?: LiteratureToolOptions,
): ToolDefinition<typeof literatureSchema, LiteratureToolDetails | undefined> {
	const agentDir = options?.agentDir ?? getAgentDir();
	let store: LiteratureStore | undefined;

	const getStore = (): LiteratureStore => {
		store ??= options?.store ?? new LiteratureStore(agentDir);
		return store;
	};

	return {
		name: "literature",
		label: "literature",
		description:
			"Durable local literature store + research verifier (agent home). Actions: add(title + doi/url), list, search, show, update, remove, verify(CrossRef/OpenAlex/arXiv metadata check), snowball(cited-by/references graph via OpenAlex), bibtex(export .bib), ingest_pdf(page-anchored [p.N] PDF extraction).",
		promptSnippet: "Durable literature store (add/list/search/update papers)",
		promptGuidelines: ["Record read papers in literature (search first, grade A-D), not in memory."],
		parameters: literatureSchema,
		executionMode: "sequential",
		async execute(_toolCallId, input, signal) {
			const details: LiteratureToolDetails = { action: input.action };
			const s = getStore();

			switch (input.action) {
				case "add": {
					const result = s.add({
						title: input.title ?? "",
						authors: input.authors,
						year: input.year,
						venue: input.venue,
						url: input.url,
						doi: input.doi,
						status: input.status,
						grade: validateGrade(input.grade) ? input.grade : undefined,
						notes: input.notes,
						evidence: input.evidence,
					});
					if (!result.ok) return { content: [{ type: "text" as const, text: result.error }], details };
					details.referenceId = result.reference.id;
					details.added = true;
					return {
						content: [
							{ type: "text" as const, text: `Recorded ${result.reference.id} (${result.reference.title})` },
						],
						details,
					};
				}
				case "list": {
					const text = formatList(s);
					details.count = s.list().length;
					return { content: [{ type: "text" as const, text }], details };
				}
				case "search": {
					const query = input.query?.trim();
					if (!query) return { content: [{ type: "text" as const, text: "search requires a query" }], details };
					const results = s.search(query);
					details.count = results.length;
					const text =
						results.length === 0
							? `No references match: ${query}`
							: results.map((entry) => `• ${entry.id}  [${entry.status}]  ${entry.title}`).join("\n");
					return { content: [{ type: "text" as const, text }], details };
				}
				case "show": {
					const id = input.referenceId?.trim();
					if (!id) return { content: [{ type: "text" as const, text: "show requires a referenceId" }], details };
					const entry = s.get(id);
					details.referenceId = id;
					if (!entry) return { content: [{ type: "text" as const, text: `Reference not found: ${id}` }], details };
					return { content: [{ type: "text" as const, text: formatReference(entry) }], details };
				}
				case "update": {
					const id = input.referenceId?.trim();
					if (!id) return { content: [{ type: "text" as const, text: "update requires a referenceId" }], details };
					details.referenceId = id;
					const result = s.update(id, {
						title: input.title,
						authors: input.authors,
						year: input.year,
						venue: input.venue,
						url: input.url,
						doi: input.doi,
						status: input.status,
						grade: input.grade !== undefined ? (validateGrade(input.grade) ? input.grade : undefined) : undefined,
						notes: input.notes,
						evidence: input.evidence,
					});
					if (!result.ok) return { content: [{ type: "text" as const, text: result.error }], details };
					return {
						content: [
							{
								type: "text" as const,
								text: `Updated ${id}: ${result.reference.title} [${result.reference.status}]`,
							},
						],
						details,
					};
				}
				case "remove": {
					const id = input.referenceId?.trim();
					if (!id) return { content: [{ type: "text" as const, text: "remove requires a referenceId" }], details };
					const result = s.remove(id);
					if (!result.ok) return { content: [{ type: "text" as const, text: result.error }], details };
					details.referenceId = id;
					details.removed = true;
					return { content: [{ type: "text" as const, text: `Removed ${id}` }], details };
				}
				case "verify": {
					const ref = input.referenceId?.trim() ? s.get(input.referenceId.trim()) : undefined;
					if (input.referenceId?.trim() && !ref) {
						return {
							content: [{ type: "text" as const, text: `Reference not found: ${input.referenceId}` }],
							details,
						};
					}
					const res = await verifyCitation({
						doi: input.doi ?? ref?.doi,
						url: input.url ?? ref?.url,
						title: input.title ?? ref?.title,
						authors: input.authors ?? ref?.authors,
						year: input.year ?? ref?.year,
						signal,
					});
					if (ref && res.authoritative && res.source && (res.status === "verified" || res.status === "mismatch")) {
						s.update(ref.id, {
							verified: res.status === "verified",
							verifiedSource: res.source,
							citationCount: res.authoritative.citationCount,
							doi: ref.doi ?? res.authoritative.doi,
						});
						details.referenceId = ref.id;
					}
					const lines = [res.message];
					if (res.authoritative) {
						const a = res.authoritative;
						lines.push(`  title: ${a.title}`);
						if (a.authors.length > 0) {
							lines.push(
								`  authors: ${a.authors.slice(0, 6).join(", ")}${a.authors.length > 6 ? " et al." : ""}`,
							);
						}
						if (a.year || a.venue) lines.push(`  venue: ${[a.year, a.venue].filter(Boolean).join(" · ")}`);
						if (a.doi) lines.push(`  doi: ${a.doi}`);
						if (a.citationCount !== undefined) lines.push(`  citations: ${a.citationCount}`);
						if (a.openAccessPdfUrl) lines.push(`  oa_pdf: ${a.openAccessPdfUrl}`);
					}
					if (res.diffs.length > 0) {
						lines.push("Discrepancies:");
						for (const d of res.diffs) lines.push(`  - ${d}`);
					}
					return { content: [{ type: "text" as const, text: lines.join("\n") }], details };
				}
				case "snowball": {
					const ref = input.referenceId?.trim() ? s.get(input.referenceId.trim()) : undefined;
					const res = await snowballCitations({
						doi: input.doi ?? ref?.doi,
						title: input.title ?? ref?.title ?? input.query,
						direction: input.direction,
						limit: input.limit,
						signal,
					});
					details.count = res.papers.length;
					if (res.status !== "ok" || res.papers.length === 0) {
						return { content: [{ type: "text" as const, text: res.message }], details };
					}
					const lines = [res.message, ""];
					for (const p of res.papers) {
						const meta = [p.year, p.venue, `cited:${p.citationCount}`].filter(Boolean).join(" · ");
						lines.push(
							`• [${p.relation}] ${p.title} (${meta})${p.doi ? `\n  doi: ${p.doi}` : p.url ? `\n  url: ${p.url}` : ""}`,
						);
					}
					return { content: [{ type: "text" as const, text: lines.join("\n") }], details };
				}
				case "bibtex": {
					const refs = input.referenceId?.trim()
						? [s.get(input.referenceId.trim())].filter((r): r is NonNullable<typeof r> => Boolean(r))
						: input.status
							? s.list().filter((r) => r.status === input.status)
							: s.list();
					details.count = refs.length;
					return { content: [{ type: "text" as const, text: formatBibtex(refs) }], details };
				}
				case "ingest_pdf": {
					const pdfPath = input.pdfPath?.trim();
					if (!pdfPath) {
						return { content: [{ type: "text" as const, text: "ingest_pdf requires pdfPath" }], details };
					}
					const extracted = await ingestPdfPaper(pdfPath, {
						pages: input.pages,
						query: input.query,
					});
					details.count = extracted.pages.length;
					const headerLines = [
						`PDF: ${extracted.path} (${extracted.totalPages} pages; extracted: ${extracted.extractedPages.join(", ") || "none"})`,
					];
					if (extracted.detectedDoi) headerLines.push(`detected_doi: ${extracted.detectedDoi}`);
					if (extracted.detectedArxivId) headerLines.push(`detected_arxiv: ${extracted.detectedArxivId}`);
					if (extracted.headings.length > 0) {
						headerLines.push(
							`headings: ${extracted.headings.map((h) => `[p.${h.page}] ${h.heading}`).join(" | ")}`,
						);
					}
					const body = extracted.pages.map((p) => `\n--- [p.${p.page}] ---\n${p.text}`).join("\n");
					return { content: [{ type: "text" as const, text: `${headerLines.join("\n")}${body}` }], details };
				}
			}
		},
		renderCall(args) {
			return new Text(
				`${theme.fg("toolTitle", theme.bold("literature"))} ${args.action}${args.title ? ` ${args.title}` : ""}`,
				0,
				0,
			);
		},
		renderResult(toolResult, _options, resultTheme) {
			const details = toolResult.details;
			const label = details?.added
				? `Recorded ${details.referenceId ?? ""}`
				: details?.removed
					? `Removed ${details.referenceId ?? ""}`
					: `${details?.action ?? "literature"}${details?.count !== undefined ? ` (${details.count})` : ""}`;
			return new Text(resultTheme.fg("accent", label), 0, 0);
		},
	};
}

export function createLiteratureTool(options?: LiteratureToolOptions): AgentTool {
	return wrapToolDefinition(createLiteratureToolDefinition(options));
}
