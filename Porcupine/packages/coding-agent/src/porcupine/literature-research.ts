/**
 * Zero-hallucination citation verification, citation-graph snowballing, and BibTeX export.
 *
 * Uses free public academic APIs (CrossRef, OpenAlex, arXiv) with polite User-Agent
 * headers and strict offline respect (PORCUPINE_OFFLINE / PI_OFFLINE).
 */

import { VERSION } from "../config.ts";
import { getProductEnvironment } from "../product-environment.ts";
import { getPorcupineUserAgent } from "../utils/porcupine-user-agent.ts";
import { type LiteratureReference, normalizeDoi } from "./literature-store.ts";

export interface AuthoritativeMetadata {
	title: string;
	authors: string[];
	year?: number;
	venue?: string;
	doi?: string;
	url?: string;
	openAlexId?: string;
	citationCount?: number;
	isRetracted?: boolean;
	openAccessPdfUrl?: string;
}

export interface CitationVerificationResult {
	status: "verified" | "mismatch" | "not_found" | "offline";
	source?: "crossref" | "openalex" | "arxiv";
	authoritative?: AuthoritativeMetadata;
	diffs: string[];
	message: string;
}

export interface SnowballPaper {
	title: string;
	authors: string[];
	year?: number;
	venue?: string;
	doi?: string;
	url?: string;
	openAlexId?: string;
	citationCount: number;
	relation: "cited_by" | "reference";
}

export interface SnowballResult {
	status: "ok" | "not_found" | "offline";
	seedTitle?: string;
	seedOpenAlexId?: string;
	papers: SnowballPaper[];
	message: string;
}

const DEFAULT_TIMEOUT_MS = 12_000;
const ARXIV_ID_RE = /\b(\d{4}\.\d{4,5}(?:v\d+)?)\b/i;

function isOffline(): boolean {
	return getProductEnvironment("OFFLINE") !== undefined;
}

export function extractArxivId(input?: string): string | undefined {
	if (!input) return undefined;
	const match = input.match(ARXIV_ID_RE);
	return match?.[1];
}

async function fetchJsonWithTimeout(url: string, signal?: AbortSignal): Promise<unknown> {
	const controller = new AbortController();
	const onAbort = () => controller.abort();
	signal?.addEventListener("abort", onAbort, { once: true });
	const timer = setTimeout(() => controller.abort(), DEFAULT_TIMEOUT_MS);
	timer.unref?.();
	try {
		const res = await fetch(url, {
			headers: {
				accept: "application/json",
				"User-Agent": getPorcupineUserAgent(VERSION),
			},
			signal: controller.signal,
		});
		if (!res.ok) return undefined;
		return (await res.json()) as unknown;
	} finally {
		clearTimeout(timer);
		signal?.removeEventListener("abort", onAbort);
	}
}

async function fetchTextWithTimeout(url: string, signal?: AbortSignal): Promise<string | undefined> {
	const controller = new AbortController();
	const onAbort = () => controller.abort();
	signal?.addEventListener("abort", onAbort, { once: true });
	const timer = setTimeout(() => controller.abort(), DEFAULT_TIMEOUT_MS);
	timer.unref?.();
	try {
		const res = await fetch(url, {
			headers: { "User-Agent": getPorcupineUserAgent(VERSION) },
			signal: controller.signal,
		});
		if (!res.ok) return undefined;
		return await res.text();
	} finally {
		clearTimeout(timer);
		signal?.removeEventListener("abort", onAbort);
	}
}

function normalizeText(value: string): string {
	return value
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, " ")
		.trim();
}

function titleSimilarity(a: string, b: string): number {
	const setA = new Set(normalizeText(a).split(" ").filter(Boolean));
	const setB = new Set(normalizeText(b).split(" ").filter(Boolean));
	if (setA.size === 0 || setB.size === 0) return 0;
	let intersection = 0;
	for (const token of setA) {
		if (setB.has(token)) intersection++;
	}
	return (2 * intersection) / (setA.size + setB.size);
}

function parseOpenAlexWork(work: Record<string, unknown>): AuthoritativeMetadata | undefined {
	const title = typeof work.display_name === "string" ? work.display_name.trim() : "";
	if (!title) return undefined;
	const authorships = Array.isArray(work.authorships) ? work.authorships : [];
	const authors = authorships
		.map((a) => {
			const author = (a as { author?: { display_name?: unknown } })?.author;
			return typeof author?.display_name === "string" ? author.display_name.trim() : "";
		})
		.filter(Boolean);
	const year = typeof work.publication_year === "number" ? work.publication_year : undefined;
	const primaryLoc = work.primary_location as
		| { source?: { display_name?: unknown }; pdf_url?: unknown; landing_page_url?: unknown }
		| undefined;
	const venue =
		typeof primaryLoc?.source?.display_name === "string" ? primaryLoc.source.display_name.trim() : undefined;
	const doi = normalizeDoi(typeof work.doi === "string" ? work.doi : undefined);
	const openAlexId = typeof work.id === "string" ? work.id.replace(/^https?:\/\/openalex\.org\//i, "") : undefined;
	const citationCount = typeof work.cited_by_count === "number" ? work.cited_by_count : undefined;
	const isRetracted = work.is_retracted === true;
	const openAccess = work.open_access as { oa_url?: unknown } | undefined;
	const openAccessPdfUrl =
		typeof primaryLoc?.pdf_url === "string"
			? primaryLoc.pdf_url
			: typeof openAccess?.oa_url === "string"
				? openAccess.oa_url
				: undefined;
	const url =
		(typeof primaryLoc?.landing_page_url === "string" && primaryLoc.landing_page_url) ||
		(doi ? `https://doi.org/${doi}` : undefined);

	return {
		title,
		authors,
		year,
		venue,
		doi,
		url,
		openAlexId,
		citationCount,
		isRetracted,
		openAccessPdfUrl,
	};
}

function parseCrossRefWork(raw: Record<string, unknown>): AuthoritativeMetadata | undefined {
	const msg = (raw.message ?? raw) as Record<string, unknown>;
	const titles = Array.isArray(msg.title) ? msg.title : [];
	const title = typeof titles[0] === "string" ? titles[0].trim() : "";
	if (!title) return undefined;
	const rawAuthors = Array.isArray(msg.author) ? msg.author : [];
	const authors = rawAuthors
		.map((a) => {
			const item = a as { given?: unknown; family?: unknown; name?: unknown };
			if (typeof item.name === "string" && item.name.trim()) return item.name.trim();
			const parts = [
				typeof item.given === "string" ? item.given.trim() : "",
				typeof item.family === "string" ? item.family.trim() : "",
			].filter(Boolean);
			return parts.join(" ");
		})
		.filter(Boolean);
	const issued = msg.issued as { "date-parts"?: unknown[][] } | undefined;
	const yearCandidate = issued?.["date-parts"]?.[0]?.[0];
	const year = typeof yearCandidate === "number" ? yearCandidate : undefined;
	const containers = Array.isArray(msg["container-title"]) ? msg["container-title"] : [];
	const venue = typeof containers[0] === "string" ? containers[0].trim() : undefined;
	const doi = normalizeDoi(typeof msg.DOI === "string" ? msg.DOI : undefined);
	const citationCount = typeof msg["is-referenced-by-count"] === "number" ? msg["is-referenced-by-count"] : undefined;
	const url = typeof msg.URL === "string" ? msg.URL : doi ? `https://doi.org/${doi}` : undefined;
	return { title, authors, year, venue, doi, url, citationCount };
}

function parseArxivAtom(xml: string, arxivId: string): AuthoritativeMetadata | undefined {
	const entryMatch = xml.match(/<entry>([\s\S]*?)<\/entry>/i);
	if (!entryMatch) return undefined;
	const entry = entryMatch[1]!;
	const titleMatch = entry.match(/<title>([\s\S]*?)<\/title>/i);
	const title = titleMatch ? titleMatch[1]!.replace(/\s+/g, " ").trim() : "";
	if (!title || title.toLowerCase() === "error") return undefined;
	const authors = [...entry.matchAll(/<author>\s*<name>([\s\S]*?)<\/name>/gi)].map((m) =>
		m[1]!.replace(/\s+/g, " ").trim(),
	);
	const pubMatch = entry.match(/<published>(\d{4})-/i);
	const year = pubMatch ? Number(pubMatch[1]) : undefined;
	const cleanId = arxivId.replace(/v\d+$/i, "");
	return {
		title,
		authors,
		year,
		venue: "arXiv",
		doi: `10.48550/arXiv.${cleanId}`,
		url: `https://arxiv.org/abs/${arxivId}`,
		openAccessPdfUrl: `https://arxiv.org/pdf/${arxivId}.pdf`,
	};
}

function computeMetadataDiffs(
	claimed: { title?: string; authors?: string[]; year?: number; doi?: string },
	auth: AuthoritativeMetadata,
): string[] {
	const diffs: string[] = [];
	if (auth.isRetracted) {
		diffs.push("RETRACTED: upstream registry flags this work as retracted.");
	}
	if (claimed.title && titleSimilarity(claimed.title, auth.title) < 0.72) {
		diffs.push(`title mismatch: claimed "${claimed.title}" vs authoritative "${auth.title}"`);
	}
	if (claimed.year !== undefined && auth.year !== undefined && claimed.year !== auth.year) {
		diffs.push(`year mismatch: claimed ${claimed.year} vs authoritative ${auth.year}`);
	}
	if (claimed.authors && claimed.authors.length > 0 && auth.authors.length > 0) {
		const firstClaimed = normalizeText(claimed.authors[0]!).split(" ").at(-1) ?? "";
		const authLastNames = auth.authors.map((a) => normalizeText(a).split(" ").at(-1) ?? "");
		if (firstClaimed && !authLastNames.includes(firstClaimed)) {
			diffs.push(`first author mismatch: claimed "${claimed.authors[0]}" vs authoritative "${auth.authors[0]}"`);
		}
	}
	return diffs;
}

/**
 * Verify a citation against CrossRef, OpenAlex, and/or arXiv.
 */
export async function verifyCitation(input: {
	doi?: string;
	arxivId?: string;
	title?: string;
	authors?: string[];
	year?: number;
	url?: string;
	signal?: AbortSignal;
}): Promise<CitationVerificationResult> {
	if (isOffline()) {
		return {
			status: "offline",
			diffs: [],
			message: "Offline mode (PORCUPINE_OFFLINE/PI_OFFLINE) is active; citation verification skipped.",
		};
	}

	const doi = normalizeDoi(input.doi ?? input.url);
	const arxivId = input.arxivId ?? extractArxivId(input.doi) ?? extractArxivId(input.url);

	let authoritative: AuthoritativeMetadata | undefined;
	let source: "crossref" | "openalex" | "arxiv" | undefined;

	// 1. Try OpenAlex by DOI first (includes citation count + retraction + OA PDF URL)
	if (doi) {
		const oa = await fetchJsonWithTimeout(
			`https://api.openalex.org/works/https://doi.org/${encodeURIComponent(doi)}`,
			input.signal,
		);
		if (oa && typeof oa === "object") {
			authoritative = parseOpenAlexWork(oa as Record<string, unknown>);
			if (authoritative) source = "openalex";
		}
	}

	// 2. Fallback to CrossRef by DOI
	if (!authoritative && doi) {
		const cr = await fetchJsonWithTimeout(`https://api.crossref.org/works/${encodeURIComponent(doi)}`, input.signal);
		if (cr && typeof cr === "object") {
			authoritative = parseCrossRefWork(cr as Record<string, unknown>);
			if (authoritative) source = "crossref";
		}
	}

	// 3. Fallback to arXiv Atom API by arXiv ID
	if (!authoritative && arxivId) {
		const xml = await fetchTextWithTimeout(
			`https://export.arxiv.org/api/query?id_list=${encodeURIComponent(arxivId)}`,
			input.signal,
		);
		if (xml) {
			authoritative = parseArxivAtom(xml, arxivId);
			if (authoritative) source = "arxiv";
		}
	}

	// 4. Fallback to OpenAlex title search
	if (!authoritative && input.title?.trim()) {
		const oaSearch = await fetchJsonWithTimeout(
			`https://api.openalex.org/works?search=${encodeURIComponent(input.title.trim())}&per-page=3`,
			input.signal,
		);
		const results = (oaSearch as { results?: unknown[] } | undefined)?.results;
		if (Array.isArray(results)) {
			for (const candidate of results) {
				const parsed = parseOpenAlexWork(candidate as Record<string, unknown>);
				if (parsed && titleSimilarity(input.title, parsed.title) >= 0.72) {
					authoritative = parsed;
					source = "openalex";
					break;
				}
			}
		}
	}

	if (!authoritative || !source) {
		return {
			status: "not_found",
			diffs: [],
			message: "No matching work found in OpenAlex, CrossRef, or arXiv.",
		};
	}

	const diffs = computeMetadataDiffs(input, authoritative);
	return {
		status: diffs.length === 0 ? "verified" : "mismatch",
		source,
		authoritative,
		diffs,
		message:
			diffs.length === 0
				? `Verified via ${source}: "${authoritative.title}" (${authoritative.year ?? "n.d."}).`
				: `Matched via ${source} with ${diffs.length} discrepancy(ies).`,
	};
}

/**
 * Traverse OpenAlex backward references and/or forward citations from a seed paper.
 */
export async function snowballCitations(input: {
	doi?: string;
	openAlexId?: string;
	title?: string;
	direction?: "references" | "cited_by" | "both";
	limit?: number;
	signal?: AbortSignal;
}): Promise<SnowballResult> {
	if (isOffline()) {
		return {
			status: "offline",
			papers: [],
			message: "Offline mode (PORCUPINE_OFFLINE/PI_OFFLINE) is active; snowballing skipped.",
		};
	}

	const direction = input.direction ?? "both";
	const limit = Math.max(1, Math.min(25, Math.floor(input.limit ?? 10)));
	const doi = normalizeDoi(input.doi);

	let seedWork: Record<string, unknown> | undefined;
	if (input.openAlexId) {
		const id = input.openAlexId.replace(/^https?:\/\/openalex\.org\//i, "");
		const res = await fetchJsonWithTimeout(`https://api.openalex.org/works/${encodeURIComponent(id)}`, input.signal);
		if (res && typeof res === "object") seedWork = res as Record<string, unknown>;
	} else if (doi) {
		const res = await fetchJsonWithTimeout(
			`https://api.openalex.org/works/https://doi.org/${encodeURIComponent(doi)}`,
			input.signal,
		);
		if (res && typeof res === "object") seedWork = res as Record<string, unknown>;
	} else if (input.title?.trim()) {
		const res = await fetchJsonWithTimeout(
			`https://api.openalex.org/works?search=${encodeURIComponent(input.title.trim())}&per-page=1`,
			input.signal,
		);
		const first = (res as { results?: unknown[] } | undefined)?.results?.[0];
		if (first && typeof first === "object") seedWork = first as Record<string, unknown>;
	}

	if (!seedWork) {
		return { status: "not_found", papers: [], message: "Seed paper not found in OpenAlex." };
	}

	const seedMeta = parseOpenAlexWork(seedWork);
	const seedId = seedMeta?.openAlexId;
	if (!seedId) {
		return { status: "not_found", papers: [], message: "Seed paper lacked an OpenAlex ID." };
	}

	const papers: SnowballPaper[] = [];

	if (direction === "cited_by" || direction === "both") {
		const citing = await fetchJsonWithTimeout(
			`https://api.openalex.org/works?filter=cites:${encodeURIComponent(seedId)}&sort=cited_by_count:desc&per-page=${limit}`,
			input.signal,
		);
		const results = (citing as { results?: unknown[] } | undefined)?.results ?? [];
		for (const item of results) {
			const parsed = parseOpenAlexWork(item as Record<string, unknown>);
			if (!parsed) continue;
			papers.push({
				title: parsed.title,
				authors: parsed.authors,
				year: parsed.year,
				venue: parsed.venue,
				doi: parsed.doi,
				url: parsed.url,
				openAlexId: parsed.openAlexId,
				citationCount: parsed.citationCount ?? 0,
				relation: "cited_by",
			});
		}
	}

	if (direction === "references" || direction === "both") {
		const refIds = (Array.isArray(seedWork.referenced_works) ? seedWork.referenced_works : [])
			.filter((r): r is string => typeof r === "string")
			.slice(0, 25)
			.map((r) => r.replace(/^https?:\/\/openalex\.org\//i, ""));
		if (refIds.length > 0) {
			const refs = await fetchJsonWithTimeout(
				`https://api.openalex.org/works?filter=openalex:${encodeURIComponent(refIds.join("|"))}&sort=cited_by_count:desc&per-page=${limit}`,
				input.signal,
			);
			const results = (refs as { results?: unknown[] } | undefined)?.results ?? [];
			for (const item of results) {
				const parsed = parseOpenAlexWork(item as Record<string, unknown>);
				if (!parsed) continue;
				papers.push({
					title: parsed.title,
					authors: parsed.authors,
					year: parsed.year,
					venue: parsed.venue,
					doi: parsed.doi,
					url: parsed.url,
					openAlexId: parsed.openAlexId,
					citationCount: parsed.citationCount ?? 0,
					relation: "reference",
				});
			}
		}
	}

	return {
		status: "ok",
		seedTitle: seedMeta?.title,
		seedOpenAlexId: seedId,
		papers,
		message: `Found ${papers.length} connected paper(s) around "${seedMeta?.title ?? seedId}".`,
	};
}

function escapeBibtex(value: string): string {
	return value.replace(/\\/g, "\\textbackslash ").replace(/([&%$#_{}])/g, "\\$1");
}

function generateCiteKey(ref: LiteratureReference, used: Set<string>): string {
	if (ref.citeKey && !used.has(ref.citeKey)) {
		used.add(ref.citeKey);
		return ref.citeKey;
	}
	const firstAuthorLast =
		(ref.authors[0] ?? "anon")
			.trim()
			.split(/\s+/)
			.at(-1)
			?.toLowerCase()
			.replace(/[^a-z0-9]/g, "") || "anon";
	const year = ref.year ? String(ref.year) : "nd";
	const titleWord =
		ref.title
			.toLowerCase()
			.split(/[^a-z0-9]+/)
			.find((w) => w.length >= 4 && !["with", "from", "that", "this", "into", "over"].includes(w)) ?? "work";
	const base = `${firstAuthorLast}${year}${titleWord}`;
	let candidate = base;
	let suffix = 98; // 'b'
	while (used.has(candidate)) {
		candidate = `${base}_${String.fromCharCode(suffix++)}`;
	}
	used.add(candidate);
	return candidate;
}

/**
 * Deterministically export LiteratureReference entries as clean BibTeX.
 */
export function formatBibtex(references: readonly LiteratureReference[]): string {
	if (references.length === 0) return "% No literature references to export.";
	const used = new Set<string>();
	const blocks: string[] = [];

	for (const ref of references) {
		const key = generateCiteKey(ref, used);
		const venueLower = (ref.venue ?? "").toLowerCase();
		const entryType =
			venueLower.includes("proceedings") ||
			/\b(neurips|icml|iclr|acl|emnlp|cvpr|iccv|aaai|sigcomm|osdi|sosp)\b/i.test(ref.venue ?? "")
				? "inproceedings"
				: ref.venue && !venueLower.includes("arxiv")
					? "article"
					: "misc";

		const fields: string[] = [];
		fields.push(`  title = {${escapeBibtex(ref.title)}}`);
		if (ref.authors.length > 0) {
			fields.push(`  author = {${ref.authors.map(escapeBibtex).join(" and ")}}`);
		}
		if (ref.year) fields.push(`  year = {${ref.year}}`);
		if (ref.venue) {
			const fieldName =
				entryType === "inproceedings" ? "booktitle" : entryType === "article" ? "journal" : "howpublished";
			fields.push(`  ${fieldName} = {${escapeBibtex(ref.venue)}}`);
		}
		if (ref.doi) fields.push(`  doi = {${ref.doi}}`);
		if (ref.url) fields.push(`  url = {${ref.url}}`);
		if (ref.verified) {
			fields.push(`  note = {Verified via ${ref.verifiedSource ?? "registry"}}`);
		}

		blocks.push(`@${entryType}{${key},\n${fields.join(",\n")}\n}`);
	}

	return blocks.join("\n\n");
}
