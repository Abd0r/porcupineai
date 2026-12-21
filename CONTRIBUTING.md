# Contributing to Porcupine

Thanks for helping make Porcupine faster, safer, and better! Every contribution — bug fixes, new themes, MCP connectors, docs, or performance wins — is welcome.

## Prerequisites

- **Rust** (stable toolchain via [rustup](https://rustup.rs/))
- **macOS** (Apple Silicon / Intel) or **Linux** (x86_64)
- Optional: `bwrap` (Bubblewrap) on Linux for OS-level sandboxing tests

## Workspace Layout

Porcupine is a 10-crate Rust workspace:

| Crate | Purpose |
| --- | --- |
| `porcupine-core` | Shared types, events, config, plans, subagent metadata, usage tracking |
| `porcupine-ai` | Provider clients, SSE streaming, model catalog, prompt caching, reasoning sync |
| `porcupine-auth` | API keys, OAuth flows, credential storage |
| `porcupine-storage` | SQLite session store (FTS5/BM25), shadow-git snapshots (`/undo`, `/redo`, `/diff`) |
| `porcupine-tools` | Built-in file/search/shell/web tools, AST policy checks, repo map |
| `porcupine-sandbox` | macOS Seatbelt / Linux `bwrap` & Landlock detection and enforcement |
| `porcupine-agent` | Agent loop, compaction, auto-gate circuit breaker, subagent swarm & steering |
| `porcupine-tui` | 120 FPS `ratatui` cockpit TUI, themes, pickers, markdown/diff rendering |
| `porcupine-server` | HTTP/WebSocket API, MCP client/catalog/OAuth/skills, triggers, Discord bridge |
| `porcupine-cli` | Main `porcupine` binary entrypoint and CLI commands |

## Local Development

```bash
# Run clippy with CI parity
cargo clippy --all-targets -- -D warnings

# Run the full test suite
cargo test --workspace

# Build the optimized release binary
cargo build --release --bin porcupine

# Quick smoke check
./target/release/porcupine --version
```

> **Note:** On macOS, some Linux-only `#[cfg(target_os = "linux")]` branches (and vice versa) are only checked by CI on Ubuntu. Avoid unnecessary `return` statements at the end of `cfg` blocks so `clippy::needless_return` stays green everywhere.

## Submitting a Pull Request

1. Fork the repo and create a focused branch (e.g. `fix/compact-gauge` or `feat/theme-gruvbox`).
2. Keep changes minimal, well-scoped, and free of personal paths, tokens, or secrets.
3. Add or update unit/integration tests when behavior changes.
4. Confirm `cargo clippy --all-targets -- -D warnings` and `cargo test --workspace` pass.
5. Open a PR against `main` using the PR template.

## Commit Style

We use concise [Conventional Commits](https://www.conventionalcommits.org/) (`feat:`, `fix:`, `docs:`, `perf:`, `chore:`, `test:`).

## Reporting Bugs & Security Issues

- Use the [Bug Report](../../issues/new?template=bug_report.yml) or [Feature Request](../../issues/new?template=feature_request.yml) issue templates.
- For security vulnerabilities, **do not** open a public issue — see [SECURITY.md](SECURITY.md).

## License

By contributing, you agree that your contributions will be licensed under the [MIT License](LICENSE).
