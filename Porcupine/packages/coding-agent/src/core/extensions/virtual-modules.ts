// Static imports of packages that extensions may use.
// Kept in a dedicated lazily-loaded module so compiled Node.js startup never
// pays to evaluate @porcupineai/ai/providers/all, @porcupineai/coding-agent's
// full barrel, or typebox subpaths unless virtualModules are actually requested
// (Bun compiled binary or TypeScript source runtime).
import * as _bundledPorcupineAgentCore from "@porcupineai/agent-core";
import * as _bundledPorcupineAiCompat from "@porcupineai/ai/compat";
import * as _bundledPorcupineAiOauth from "@porcupineai/ai/oauth";
import * as _bundledPorcupineAiProviders from "@porcupineai/ai/providers/all";
import * as _bundledPorcupineTui from "@porcupineai/tui";
import * as _bundledTypebox from "typebox";
import * as _bundledTypeboxCompile from "typebox/compile";
import * as _bundledTypeboxValue from "typebox/value";
import * as _bundledPorcupineCodingAgent from "../../index.ts";

/** Modules available to extensions via virtualModules (for compiled Bun binary / TS source runtime) */
export const VIRTUAL_MODULES: Record<string, unknown> = {
	typebox: _bundledTypebox,
	"typebox/compile": _bundledTypeboxCompile,
	"typebox/value": _bundledTypeboxValue,
	"@sinclair/typebox": _bundledTypebox,
	"@sinclair/typebox/compile": _bundledTypeboxCompile,
	"@sinclair/typebox/value": _bundledTypeboxValue,
	"@porcupineai/agent-core": _bundledPorcupineAgentCore,
	"@porcupineai/tui": _bundledPorcupineTui,
	// Extensions resolve the porcupine-ai root to the compat entrypoint (a strict
	// superset of the core entrypoint): existing extensions using the old
	// global API keep working at runtime until compat is removed.
	"@porcupineai/ai": _bundledPorcupineAiCompat,
	"@porcupineai/ai/compat": _bundledPorcupineAiCompat,
	"@porcupineai/ai/oauth": _bundledPorcupineAiOauth,
	"@porcupineai/ai/providers/all": _bundledPorcupineAiProviders,
	"@porcupineai/coding-agent": _bundledPorcupineCodingAgent,
	"@mariozechner/porcupine-agent-core": _bundledPorcupineAgentCore,
	"@mariozechner/porcupine-tui": _bundledPorcupineTui,
	"@mariozechner/porcupine-ai": _bundledPorcupineAiCompat,
	"@mariozechner/porcupine-ai/compat": _bundledPorcupineAiCompat,
	"@mariozechner/porcupine-ai/oauth": _bundledPorcupineAiOauth,
	"@mariozechner/porcupine-ai/providers/all": _bundledPorcupineAiProviders,
	"@mariozechner/porcupine-coding-agent": _bundledPorcupineCodingAgent,
};
