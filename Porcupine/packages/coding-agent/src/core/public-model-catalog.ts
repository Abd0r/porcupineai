/**
 * Public model catalog auto-updater backed by models.dev (https://models.dev/api.json).
 *
 * Keeps Porcupine's built-in provider model lists fresh without requiring a custom
 * catalog server or waiting for a new Porcupine release:
 *  - Coalesces concurrent provider refreshes into a single HTTP GET (with ETag).
 *  - Persists per-provider overlays in the existing FileModelsStore (~/.porcupine/agent/models-store.json).
 *  - Preserves each provider's baseline api/baseUrl/headers/compat templates.
 *  - Fails soft offline: baseline + last cached catalog remain usable.
 */

import type { Api, Model, ModelsStore, ModelsStoreEntry, Provider, ProviderModelsStore } from "@porcupineai/ai";
import { VERSION } from "../config.ts";
import { getProductEnvironment } from "../product-environment.ts";
import { getPorcupineUserAgent } from "../utils/porcupine-user-agent.ts";
import { REMOTE_CATALOG_REFRESH_INTERVAL_MS } from "./remote-catalog-provider.ts";

export const DEFAULT_MODELS_DEV_URL = "https://models.dev/api.json";

/** Short in-memory coalescing window so refreshing 20+ providers uses 1 HTTP call. */
const IN_MEMORY_CATALOG_TTL_MS = 5 * 60 * 1000;

interface ModelsDevModel {
	id?: string;
	name?: string;
	tool_call?: boolean;
	reasoning?: boolean;
	limit?: {
		context?: number;
		output?: number;
	};
	cost?: {
		input?: number;
		output?: number;
		cache_read?: number;
		cache_write?: number;
	};
	modalities?: {
		input?: string[];
	};
}

interface ModelsDevProvider {
	models?: Record<string, ModelsDevModel>;
}

type ModelsDevCatalog = Record<string, ModelsDevProvider>;

/**
 * Maps Porcupine built-in provider IDs to their upstream models.dev provider keys.
 * Providers absent from this map are left untouched (e.g. local/custom gateways).
 */
export const PORCUPINE_TO_MODELS_DEV_PROVIDER: Readonly<Record<string, string>> = {
	openai: "openai",
	anthropic: "anthropic",
	google: "google",
	xai: "xai",
	groq: "groq",
	cerebras: "cerebras",
	openrouter: "openrouter",
	mistral: "mistral",
	deepseek: "deepseek",
	together: "togetherai",
	fireworks: "fireworks-ai",
	minimax: "minimax",
	"minimax-cn": "minimax-cn",
	zai: "zai",
	"kimi-coding": "kimi-for-coding",
	huggingface: "huggingface",
	"vercel-ai-gateway": "vercel",
	opencode: "opencode",
	"opencode-go": "opencode-go",
	"github-copilot": "github-copilot",
	"amazon-bedrock": "amazon-bedrock",
	"google-vertex": "google-vertex",
};

interface CachedPublicCatalog {
	url: string;
	catalog: ModelsDevCatalog;
	etag?: string;
	fetchedAt: number;
}

let cachedCatalog: CachedPublicCatalog | undefined;
let inflightCatalogFetch: Promise<CachedPublicCatalog | undefined> | undefined;

/** Test helper: reset the module-level models.dev fetch cache. */
export function resetPublicCatalogCacheForTests(): void {
	cachedCatalog = undefined;
	inflightCatalogFetch = undefined;
}

export function resolveModelsDevUrl(explicitUrl?: string): string | undefined {
	const raw = explicitUrl ?? getProductEnvironment("MODELS_DEV_URL") ?? DEFAULT_MODELS_DEV_URL;
	const trimmed = raw.trim();
	if (!trimmed || trimmed.toLowerCase() === "off" || trimmed.toLowerCase() === "false") {
		return undefined;
	}
	return trimmed;
}

async function fetchModelsDevCatalog(
	url: string,
	options: { force?: boolean; signal?: AbortSignal },
): Promise<CachedPublicCatalog | undefined> {
	const now = Date.now();
	if (
		!options.force &&
		cachedCatalog &&
		cachedCatalog.url === url &&
		now - cachedCatalog.fetchedAt < IN_MEMORY_CATALOG_TTL_MS
	) {
		return cachedCatalog;
	}

	if (inflightCatalogFetch) {
		return inflightCatalogFetch;
	}

	const task = (async (): Promise<CachedPublicCatalog | undefined> => {
		const etag = cachedCatalog?.url === url ? cachedCatalog.etag : undefined;
		const response = await fetch(url, {
			headers: {
				accept: "application/json",
				"User-Agent": getPorcupineUserAgent(VERSION),
				...(etag ? { "if-none-match": etag } : {}),
			},
			signal: options.signal,
		});
		if (options.signal?.aborted) return cachedCatalog;

		const fetchedAt = Date.now();
		if (response.status === 304 && cachedCatalog && cachedCatalog.url === url) {
			cachedCatalog = { ...cachedCatalog, fetchedAt };
			return cachedCatalog;
		}
		if (!response.ok) {
			throw new Error(`Public model catalog request failed (${url}): ${response.status}`);
		}
		const raw = (await response.json()) as unknown;
		if (typeof raw !== "object" || raw === null || Array.isArray(raw)) {
			throw new Error(`Invalid public model catalog payload from ${url}`);
		}
		cachedCatalog = {
			url,
			catalog: raw as ModelsDevCatalog,
			etag: response.headers.get("etag") ?? undefined,
			fetchedAt,
		};
		return cachedCatalog;
	})();

	inflightCatalogFetch = task;
	try {
		return await task;
	} finally {
		if (inflightCatalogFetch === task) {
			inflightCatalogFetch = undefined;
		}
	}
}

function mergeModels(baseline: readonly Model<Api>[], dynamic: readonly Model<Api>[]): Model<Api>[] {
	const merged = [...baseline];
	for (const model of dynamic) {
		const index = merged.findIndex((entry) => entry.id === model.id);
		if (index >= 0) merged[index] = model;
		else merged.push(model);
	}
	return merged;
}

/**
 * Project models.dev entries for `providerId` into Porcupine `Model<Api>` records,
 * anchored to the provider's baseline `api` / `baseUrl` / `headers` / `compat` template.
 */
export function extractProviderModelsFromModelsDev(
	providerId: string,
	baseline: readonly Model<Api>[],
	catalog: ModelsDevCatalog,
): Model<Api>[] {
	const upstreamKey = PORCUPINE_TO_MODELS_DEV_PROVIDER[providerId];
	if (!upstreamKey) return [];
	const providerEntry = catalog[upstreamKey];
	if (!providerEntry?.models || typeof providerEntry.models !== "object") return [];
	if (baseline.length === 0) return [];

	const template = baseline[0]!;
	const baselineById = new Map(baseline.map((m) => [m.id, m]));
	const out: Model<Api>[] = [];

	for (const [modelKey, raw] of Object.entries(providerEntry.models)) {
		if (!raw || typeof raw !== "object") continue;
		if (raw.tool_call === false) continue;

		const id = (typeof raw.id === "string" && raw.id.trim()) || modelKey;
		if (!id) continue;

		const existing = baselineById.get(id);
		const contextWindow =
			typeof raw.limit?.context === "number" && raw.limit.context > 0
				? raw.limit.context
				: (existing?.contextWindow ?? 128_000);
		const maxTokens =
			typeof raw.limit?.output === "number" && raw.limit.output > 0
				? raw.limit.output
				: (existing?.maxTokens ?? Math.min(16_384, contextWindow));

		const rawInputs = Array.isArray(raw.modalities?.input) ? raw.modalities.input : undefined;
		const input: Model<Api>["input"] = rawInputs?.includes("image")
			? ["text", "image"]
			: existing?.input
				? [...existing.input]
				: ["text"];

		const cost = {
			input: typeof raw.cost?.input === "number" ? raw.cost.input : (existing?.cost.input ?? 0),
			output: typeof raw.cost?.output === "number" ? raw.cost.output : (existing?.cost.output ?? 0),
			cacheRead: typeof raw.cost?.cache_read === "number" ? raw.cost.cache_read : (existing?.cost.cacheRead ?? 0),
			cacheWrite:
				typeof raw.cost?.cache_write === "number" ? raw.cost.cache_write : (existing?.cost.cacheWrite ?? 0),
		};

		const projected: Model<Api> = {
			...(existing ?? {}),
			id,
			name: (typeof raw.name === "string" && raw.name.trim()) || existing?.name || id,
			api: existing?.api ?? template.api,
			provider: providerId,
			baseUrl: existing?.baseUrl ?? template.baseUrl,
			reasoning: typeof raw.reasoning === "boolean" ? raw.reasoning : (existing?.reasoning ?? false),
			input,
			cost,
			contextWindow,
			maxTokens,
			...(existing?.headers ? { headers: existing.headers } : template.headers ? { headers: template.headers } : {}),
			...(existing?.compat ? { compat: existing.compat } : {}),
		};
		out.push(projected);
	}

	return out;
}

function cachedRemoteModels(
	entry: ModelsStoreEntry | undefined,
	localGeneratedAt: number | undefined,
): readonly Model<Api>[] {
	if (!entry) return [];
	if (localGeneratedAt !== undefined && (entry.lastModified === undefined || entry.lastModified <= localGeneratedAt)) {
		return [];
	}
	return entry.models;
}

const PUBLIC_CATALOG_MARKER = Symbol("porcupine.publicModelCatalog");

interface PublicCatalogTaggedProvider extends Provider {
	[PUBLIC_CATALOG_MARKER]?: true;
}

function createScopedProviderStore(modelsStore: ModelsStore, providerId: string): ProviderModelsStore {
	return {
		read: () => modelsStore.read(providerId),
		write: (entry) => modelsStore.write(providerId, entry),
		delete: () => modelsStore.delete(providerId),
	};
}

/**
 * Refresh every public-catalog-wrapped provider in `providers` regardless of
 * whether the user has configured credentials for that provider yet.
 * Coalesces into a single HTTP GET to models.dev when `allowNetwork` is true.
 */
export async function refreshPublicCatalogProviders(
	providers: Iterable<Provider>,
	modelsStore: ModelsStore,
	options: { allowNetwork?: boolean; force?: boolean; signal?: AbortSignal } = {},
): Promise<void> {
	const targets: Provider[] = [];
	for (const provider of providers) {
		if ((provider as PublicCatalogTaggedProvider)[PUBLIC_CATALOG_MARKER] && provider.refreshModels) {
			targets.push(provider);
		}
	}
	if (targets.length === 0) return;

	await Promise.allSettled(
		targets.map((provider) =>
			provider.refreshModels?.({
				credential: { type: "api_key" },
				store: createScopedProviderStore(modelsStore, provider.id),
				allowNetwork: options.allowNetwork ?? false,
				force: options.force,
				signal: options.signal,
			}),
		),
	);
}

/**
 * Wrap a built-in provider with automatic models.dev catalog refresh.
 * Uses the provider's baseline models as transport/API templates and persists
 * updates to the existing ModelsStore (models-store.json).
 */
export function withPublicModelCatalog(
	provider: Provider,
	options?: { modelsDevUrl?: string; localGeneratedAt?: number },
): Provider {
	const url = resolveModelsDevUrl(options?.modelsDevUrl);
	if (!url || !PORCUPINE_TO_MODELS_DEV_PROVIDER[provider.id]) {
		return provider;
	}

	let dynamicModels: readonly Model<Api>[] = [];
	let inflightRefresh: Promise<void> | undefined;

	const wrapped: PublicCatalogTaggedProvider = {
		...provider,
		[PUBLIC_CATALOG_MARKER]: true,
		getModels: () => mergeModels(provider.getModels(), dynamicModels),
		refreshModels: (context) => {
			inflightRefresh ??= (async () => {
				try {
					const stored = await context.store.read();
					dynamicModels = cachedRemoteModels(stored, options?.localGeneratedAt).filter(
						(model) => model.provider === provider.id,
					);
					if (!context.allowNetwork || context.signal?.aborted) return;
					if (
						!context.force &&
						stored?.checkedAt !== undefined &&
						stored.lastModified !== undefined &&
						Date.now() - stored.checkedAt < REMOTE_CATALOG_REFRESH_INTERVAL_MS
					) {
						return;
					}

					const fetched = await fetchModelsDevCatalog(url, {
						force: context.force,
						signal: context.signal,
					});
					if (!fetched || context.signal?.aborted) return;

					const refreshed = extractProviderModelsFromModelsDev(provider.id, provider.getModels(), fetched.catalog);
					const checkedAt = Date.now();
					const entry: ModelsStoreEntry = {
						models: refreshed,
						checkedAt,
						lastModified: checkedAt,
						etag: fetched.etag,
					};
					dynamicModels = cachedRemoteModels(entry, options?.localGeneratedAt);
					await context.store.write(entry);
				} finally {
					inflightRefresh = undefined;
				}
			})();
			return inflightRefresh;
		},
	};
	return wrapped;
}
