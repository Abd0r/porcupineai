/**
 * Pure JSON Schema compactor for LLM tool definitions.
 *
 * Reduces tool-schema token overhead without altering JSON Schema validation
 * semantics or runtime behavior:
 *  - Collapses TypeBox `anyOf: [{ const: "a", type: "string" }, ...]` literal
 *    unions into standard `{ type: "string", enum: ["a", ...] }` (~65-75%
 *    smaller per enum field).
 *  - Drops redundant field descriptions that merely repeat the enum values
 *    (e.g. `"list | create | show | ..."`).
 *  - Removes empty `description` strings.
 */

function isPlainObject(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isRedundantEnumDescription(description: string, enumValues: readonly unknown[]): boolean {
	const tokens = description
		.split(/[\s|,/;]+/)
		.map((t) => t.trim())
		.filter(Boolean);
	if (tokens.length === 0 || tokens.length !== enumValues.length) {
		return false;
	}
	const enumSet = new Set(enumValues.map((v) => String(v)));
	return tokens.every((token) => enumSet.has(token));
}

function tryCollapseLiteralAnyOf(node: Record<string, unknown>): Record<string, unknown> | null {
	const anyOf = node.anyOf;
	if (!Array.isArray(anyOf) || anyOf.length === 0) {
		return null;
	}
	let sharedType: string | undefined;
	const values: unknown[] = [];

	for (const branch of anyOf) {
		if (!isPlainObject(branch)) return null;
		const keys = Object.keys(branch);
		if (!("const" in branch)) return null;
		// Only collapse pure literal branches (const + optional type)
		if (keys.some((k) => k !== "const" && k !== "type")) return null;
		const branchType = typeof branch.type === "string" ? branch.type : typeof branch.const;
		if (sharedType === undefined) {
			sharedType = branchType;
		} else if (sharedType !== branchType) {
			return null;
		}
		values.push(branch.const);
	}

	const out: Record<string, unknown> = {};
	for (const [key, value] of Object.entries(node)) {
		if (key === "anyOf") continue;
		out[key] = value;
	}
	if (sharedType === "string" || sharedType === "number" || sharedType === "boolean") {
		out.type = sharedType;
	}
	out.enum = values;
	if (typeof out.description === "string" && isRedundantEnumDescription(out.description, values)) {
		delete out.description;
	}
	return out;
}

function compactNode(node: unknown): unknown {
	if (Array.isArray(node)) {
		return node.map(compactNode);
	}
	if (!isPlainObject(node)) {
		return node;
	}

	const collapsed = tryCollapseLiteralAnyOf(node);
	const source = collapsed ?? node;
	const out: Record<string, unknown> = {};

	for (const [key, value] of Object.entries(source)) {
		if (key === "description" && typeof value === "string") {
			const trimmed = value.trim();
			if (trimmed.length === 0) continue;
			if (Array.isArray(source.enum) && isRedundantEnumDescription(trimmed, source.enum)) {
				continue;
			}
			out[key] = trimmed;
			continue;
		}
		out[key] = compactNode(value);
	}

	return out;
}

/**
 * Return a token-compact copy of a tool's JSON Schema parameters.
 * Preserves all validation constraints and TypeBox/AJV compatibility.
 */
export function compactToolSchema<T>(schema: T): T {
	if (!isPlainObject(schema)) {
		return schema;
	}
	return compactNode(schema) as T;
}
