#!/usr/bin/env node
/**
 * CLI entry point for the refactored coding agent.
 * Uses main.ts with AgentSession and new mode modules.
 *
 * Test with: npx tsx src/cli-new.ts [args...]
 */
// MUST stay first: exits with an actionable message on an unsupported Node.js
// before the module graph below import-evaluates `undici` (see cli/node-version.ts).
import { enableCompileCache } from "node:module";
import "./cli/node-version.ts";
try {
	enableCompileCache();
} catch {
	// Ignore if compile cache directory is read-only or unavailable
}

import { APP_NAME, VERSION } from "./config.ts";
import { setProductEnvironment } from "./product-environment.ts";

const rawArgs = process.argv.slice(2);
if (rawArgs.length === 1 && (rawArgs[0] === "--version" || rawArgs[0] === "-v")) {
	console.log(VERSION);
	process.exit(0);
}

process.title = APP_NAME;
setProductEnvironment("CODING_AGENT", "true");
// Filter only the known-noisy runtime warning classes (experimental/deprecation)
// instead of silently swallowing ALL Node warnings. Everything else (app and
// third-party warnings, unhandled diagnostics) is forwarded unchanged, so real
// signals are not hidden.
{
	const realEmitWarning = process.emitWarning.bind(process);
	process.emitWarning = ((warning, ...args: Array<unknown>) => {
		// Classify the warning so we only silence the genuinely noisy
		// experimental/deprecation classes (see BUG-16). Accept all three overload
		// shapes: (warning, name, ctor), (warning, {type,...}), (warning, Error).
		let typeName = "";
		if (typeof args[0] === "string") typeName = args[0];
		else if (args[0] && typeof args[0] === "object") {
			const opts = args[0] as { type?: unknown; name?: unknown };
			typeName = String(opts.type ?? opts.name ?? "");
		} else if (warning instanceof Error) {
			typeName = warning.name ?? "";
		}
		if (typeName === "DeprecationWarning" || typeName === "ExperimentalWarning") return;
		(realEmitWarning as (...w: unknown[]) => void)(warning, ...args);
	}) as typeof process.emitWarning;
}

// Never die silently on an unhandled rejection; surface a clean message and a
// non-zero exit so pipeline consumers and CI see the failure.
process.on("unhandledRejection", (reason) => {
	const message = reason instanceof Error ? reason.message : String(reason);
	// Avoid an em-dash in user-facing text.
	console.error(`Error: Unhandled rejection: ${message}`);
	process.exitCode = 1;
});

async function runCli(): Promise<void> {
	if (rawArgs.length === 1 && (rawArgs[0] === "--help" || rawArgs[0] === "-h")) {
		const { printHelp } = await import("./cli/args.ts");
		printHelp();
		process.exit(0);
	}

	// Configure undici's global dispatcher before provider SDKs issue requests.
	// Runtime settings are applied once SettingsManager has loaded global/project settings.
	const [{ configureHttpDispatcher }, { main }] = await Promise.all([
		import("./core/http-dispatcher.ts"),
		import("./main.ts"),
	]);
	configureHttpDispatcher();
	await main(rawArgs);
}

runCli().catch((error) => {
	const message = error instanceof Error ? error.message : String(error);
	console.error(`Error: ${message}`);
	process.exitCode = 1;
});
