import {
	createProvider,
	InMemoryModelsStore,
	type Model,
	type ModelsStoreEntry,
	type ProviderModelsStore,
} from "@porcupineai/ai";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ModelRuntime } from "../src/core/model-runtime.ts";
import {
	extractProviderModelsFromModelsDev,
	resetPublicCatalogCacheForTests,
	withPublicModelCatalog,
} from "../src/core/public-model-catalog.ts";

function makeModel(provider: string, id: string, baseUrl: string): Model<"openai-completions"> {
	return {
		id,
		name: id,
		api: "openai-completions",
		provider,
		baseUrl,
		reasoning: false,
		input: ["text"],
		cost: { input: 1, output: 2, cacheRead: 0, cacheWrite: 0 },
		contextWindow: 128_000,
		maxTokens: 16_384,
	};
}

function makeProvider(id: string, baseUrl: string, staticId: string) {
	return withPublicModelCatalog(
		createProvider({
			id,
			auth: { apiKey: { name: id, resolve: async () => ({ auth: {} }) } },
			models: [makeModel(id, staticId, baseUrl)],
			api: {
				stream: () => {
					throw new Error("not used");
				},
				streamSimple: () => {
					throw new Error("not used");
				},
			},
		}),
		{ modelsDevUrl: "https://models.dev/api.json" },
	);
}

function scopedStore(store: InMemoryModelsStore, providerId: string): ProviderModelsStore {
	return {
		read: () => store.read(providerId),
		write: (entry: ModelsStoreEntry) => store.write(providerId, entry),
		delete: () => store.delete(providerId),
	};
}

afterEach(() => {
	resetPublicCatalogCacheForTests();
	vi.restoreAllMocks();
});

describe("public model catalog (models.dev auto-update)", () => {
	it("coalesces concurrent refreshes across providers into a single HTTP GET", async () => {
		const payload = {
			openai: {
				models: {
					"gpt-next-preview": {
						id: "gpt-next-preview",
						name: "GPT Next Preview",
						tool_call: true,
						reasoning: true,
						limit: { context: 400_000, output: 64_000 },
						cost: { input: 2.5, output: 10, cache_read: 0.25 },
						modalities: { input: ["text", "image"] },
					},
					"whisper-1": {
						id: "whisper-1",
						name: "Whisper",
						tool_call: false,
					},
				},
			},
			anthropic: {
				models: {
					"claude-next": {
						id: "claude-next",
						name: "Claude Next",
						tool_call: true,
						reasoning: true,
						limit: { context: 200_000, output: 32_000 },
						cost: { input: 3, output: 15, cache_read: 0.3, cache_write: 3.75 },
					},
				},
			},
		};

		const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(
			async () =>
				new Response(JSON.stringify(payload), {
					status: 200,
					headers: { "content-type": "application/json", etag: '"v1"' },
				}),
		);

		const store = new InMemoryModelsStore();
		const openai = makeProvider("openai", "https://api.openai.com/v1", "gpt-static");
		const anthropic = makeProvider("anthropic", "https://api.anthropic.com", "claude-static");

		await Promise.all([
			openai.refreshModels?.({
				credential: { type: "api_key" },
				store: scopedStore(store, "openai"),
				allowNetwork: true,
			}),
			anthropic.refreshModels?.({
				credential: { type: "api_key" },
				store: scopedStore(store, "anthropic"),
				allowNetwork: true,
			}),
		]);

		expect(fetchSpy).toHaveBeenCalledTimes(1);
		expect(openai.getModels().map((m) => m.id)).toEqual(["gpt-static", "gpt-next-preview"]);
		expect(anthropic.getModels().map((m) => m.id)).toEqual(["claude-static", "claude-next"]);

		const gptNext = openai.getModels().find((m) => m.id === "gpt-next-preview")!;
		expect(gptNext.baseUrl).toBe("https://api.openai.com/v1");
		expect(gptNext.contextWindow).toBe(400_000);
		expect(gptNext.input).toEqual(["text", "image"]);
		expect(gptNext.reasoning).toBe(true);
	});

	it("loads persisted models offline from ModelsStore without touching the network", async () => {
		const store = new InMemoryModelsStore();
		const cached = makeModel("openai", "gpt-cached-offline", "https://api.openai.com/v1");
		await store.write("openai", {
			models: [cached],
			checkedAt: Date.now(),
			lastModified: Date.now(),
		});

		const fetchSpy = vi.spyOn(globalThis, "fetch");
		const openai = makeProvider("openai", "https://api.openai.com/v1", "gpt-static");
		await openai.refreshModels?.({
			credential: { type: "api_key" },
			store: scopedStore(store, "openai"),
			allowNetwork: false,
		});

		expect(fetchSpy).not.toHaveBeenCalled();
		expect(openai.getModels().map((m) => m.id)).toEqual(["gpt-static", "gpt-cached-offline"]);
	});

	it("preserves existing baseline model api/headers when updating metadata", () => {
		const baseline = [
			{
				...makeModel("openai", "gpt-5", "https://api.openai.com/v1"),
				headers: { "x-custom": "1" },
			},
		];
		const extracted = extractProviderModelsFromModelsDev("openai", baseline, {
			openai: {
				models: {
					"gpt-5": {
						id: "gpt-5",
						name: "GPT-5 Updated",
						tool_call: true,
						limit: { context: 500_000, output: 32_000 },
					},
				},
			},
		});
		expect(extracted).toHaveLength(1);
		expect(extracted[0]?.name).toBe("GPT-5 Updated");
		expect(extracted[0]?.contextWindow).toBe(500_000);
		expect(extracted[0]?.headers).toEqual({ "x-custom": "1" });
	});

	it("ModelRuntime.create supports non-blocking backgroundCatalogRefresh", async () => {
		vi.stubEnv("PI_OFFLINE", undefined);
		const payload = {
			openai: {
				models: {
					"gpt-bg-auto-2026": {
						id: "gpt-bg-auto-2026",
						name: "GPT BG Auto 2026",
						tool_call: true,
						limit: { context: 256_000, output: 16_384 },
					},
				},
			},
		};
		const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation(
			async () =>
				new Response(JSON.stringify(payload), {
					status: 200,
					headers: { "content-type": "application/json" },
				}),
		);

		const runtime = await ModelRuntime.create({
			modelsPath: null,
			modelsStore: new InMemoryModelsStore(),
			backgroundCatalogRefresh: true,
			modelsDevUrl: "https://models.dev/api.json",
		});

		await vi.waitFor(() => {
			expect(fetchSpy).toHaveBeenCalledTimes(1);
			expect(runtime.getModels().some((m) => m.id === "gpt-bg-auto-2026")).toBe(true);
		});
	});
});
