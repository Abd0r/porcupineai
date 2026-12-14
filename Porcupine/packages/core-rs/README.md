# porcupine-rs

Rust-first Porcupine binary. Instant local UI and filesystem commands live here. LLM providers, MCP, and TypeScript extensions stay in the existing Node CLI, reached over `--mode rpc`.

This crate is not published to npm. Build it from the repo.

## Commands

From `porcupine-rs --help`:

```text
porcupine-rs                 Launch the Rust TUI, bridged to the TS runtime
porcupine-rs --version       Print version without starting Node
porcupine-rs --help          Show help without starting Node
porcupine-rs find <glob>     .gitignore-aware file search
porcupine-rs grep <pattern>  .gitignore-aware content search
```

`find` / `grep` walk with the `ignore` crate, skip `.git` and `node_modules`, and do not start Node.

## RPC bridge

The TUI path spawns `porcupine --mode rpc` (or `node <cli.js> --mode rpc` when a CLI path is passed) and speaks line-delimited JSON on stdin/stdout. Rust owns boot, input, rendering, and the local FS commands. TypeScript owns models, MCP, and extensions.

See [RPC mode](../coding-agent/docs/rpc.md).

## Palette

The Rust TUI uses the same Ember Neon accents as the default dark theme:

| Token | Hex |
|---|---|
| Warm Neon Orange | `#FF7A33` |
| Soft apricot | `#F59E6C` |
| Text | `#ECECEC` |
| Muted | `#9CA3AF` |
| Dim | `#6B7280` |

## Build

```bash
cd Porcupine/packages/core-rs
cargo test
cargo clippy -- -D warnings
cargo build --release
./target/release/porcupine-rs --help
```

CI job `rust-check-test` runs those three cargo steps in this package.

## Layout

```
src/main.rs         CLI, TUI, find, grep
src/rpc_bridge.rs   JSON-RPC child to porcupine --mode rpc
Cargo.toml          bin name: porcupine-rs
```
