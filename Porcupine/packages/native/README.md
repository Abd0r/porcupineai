# @porcupineai/native

Optional Rust N-API addon for Porcupine. Callers load it through `loadNativeBinding()`. If the `.node` file is missing, fails to load, or `PORCUPINE_DISABLE_NATIVE=1` is set, the function returns `null` and the TypeScript path stays in use.

This package is a workspace dependency of `@porcupineai/tui` and `@porcupineai/coding-agent`. It is not a standalone CLI.

## What it accelerates

| Binding | Used by | Purpose |
|---|---|---|
| `stripTerminalSequences` | `@porcupineai/tui` | Strip ANSI / terminal sequences |
| `visibleWidthFast` | `@porcupineai/tui` | Visible column width (ANSI + tabs) |
| `truncateFragmentFast` | `@porcupineai/tui` | Truncate to a column width |
| `fuzzyMatch` / `fuzzyFilterIndices` | `@porcupineai/tui` | Fuzzy filter for path pickers |
| `findFiles` | `find` tool | In-process glob walk (`.gitignore`, skips `.git` and `node_modules`) |
| `grepFiles` | `grep` tool | In-process content search with glob / context / limits |
| `generateDiffString` | `edit` diff | In-process unified diff |
| `listSessionFilesSorted` | session manager | Sorted session file listing |
| `compactSessionJsonlToJsonArray` | session I/O | JSONL compaction helper |

Find and grep use the `ignore` crate (`WalkBuilder`) instead of spawning `fd` / `rg` when the addon loaded.

## Load and disable

```ts
import { loadNativeBinding } from "@porcupineai/native";

const native = loadNativeBinding(); // PorcupineNativeBinding | null
if (native) {
  native.findFiles(root, "*.ts", 2000);
}
```

| Control | Effect |
|---|---|
| Addon present at `prebuilds/<platform>-<arch>/porcupine-native.node` | Loaded once, then cached |
| File missing or `require()` throws | Returns `null` |
| `PORCUPINE_DISABLE_NATIVE=1` | Skip load, return `null` |

`resetNativeBindingCache()` exists for A/B tests and `Porcupine/scripts/bench-native.mjs`.

## Build

Requires Rust (stable) and Node.js 22.19+.

```bash
cd Porcupine/packages/native
npm run build:rust   # cargo build --release && copy into prebuilds/
npm run build        # TypeScript wrapper (tsgo)
npm run test:rust    # cargo test
```

CI job `rust-check-test` runs `cargo test`, `cargo clippy -- -D warnings`, and `cargo build --release` in this package.

## Layout

```
src/lib.rs          crate root
src/tui_kernel.rs   ANSI width / truncate / fuzzy
src/fs_engine.rs    find / grep / diff
src/session_io.rs   session file listing + JSONL helper
src/index.ts        JS loader + types
scripts/copy-addon.mjs
```
