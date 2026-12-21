# Changelog

All notable changes to Porcupine are documented in this file.
Format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and [Semantic Versioning](https://semver.org/).

## [0.2.1] - 2026-12-21

### Added
- Exported 75 built-in `SKILL.md` skills (83 files across 18 categories) from `legacy-ts` into `skills/` with `skills/README.md` quick-install guide (#196).
- Added `install.sh` one-line prebuilt binary installer with `SHA256SUMS.txt` verification and updated `README.md` install docs (#203).
- Added concise `v0.2.x` documentation under `docs/` (`commands.md`, `mcp-and-skills.md`, `subagents-and-safety.md`) (#203).
- Added community health files (`CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, `SECURITY.md`, `CHANGELOG.md`, issue/PR templates, `dependabot.yml`) (#195).

### Fixed
- Eliminated flaky Linux `ETXTBSY` (`Text file busy`) race in `bridges` integration test helper `write_stub` and iMessage send test (#203).

## [0.2.0] - 2026-12-21

### Added
- Complete native Rust rewrite replacing the legacy Node.js/TypeScript harness (legacy source archived on `legacy-ts`).
- Single static binary with ~5 ms median cold start and zero Node.js/Python runtime dependencies.
- 120 FPS `ratatui` cockpit TUI with Ember Neon + 7 high-contrast themes (`/theme`), live markdown & syntax highlighting, diff coloring, mouse selection, draggable scrollbar, `Ctrl+K` palette, `Ctrl+F` search, `@file` fuzzy mentions, inline `!cmd`/`!!cmd`, `Ctrl+G` `$EDITOR`, and `Ctrl+V` image paste.
- Auto-syncing multi-provider model & reasoning registry (Anthropic API + Claude OAuth, OpenAI Chat/Responses/Codex, Google Gemini, DeepSeek, Groq, Mistral, xAI, OpenRouter, OpenCode, and 30+ catalog providers).
- Aggressive token optimization & prompt caching: byte-frozen system prefix, rolling prompt cache, deferred tool loading (`capability_search` + `invoke_tool`), 100k hysteresis compaction with LLM checkpoint summaries, auto context-overflow recovery, and OpenCode-aligned live context gauge + `/tokens`.
- Detached unlimited-step subagent swarm surviving Main Agent cancellation (`/kill @<name>`), 12 auto-assigned names (`@atlas`, `@nova`, `@quill`, …), direct live `steer` injection, worker-to-worker messaging, and configurable concurrency/model/thinking in `/settings`.
- Shadow-git workspace snapshots (`/undo`, `/redo`, `/diff`, `/rewind <turn#>`).
- 20-connector MCP catalog with RFC 9728/8414 OAuth + PKCE, automatic `SKILL.md` syncing, layered `mcp.json`, and hardline SQL/shell/credential guards.
- `HEARTBEAT.md` proactivity, event triggers, persistent scheduled tasks (`/tasks`, `/remind`), and real-time Discord Gateway bridge with live tool feeds, 60s heartbeats, reactions, and full `/commands`.
- Multi-platform GitHub Actions release workflow (`aarch64-apple-darwin`, `x86_64-apple-darwin`, `x86_64-unknown-linux-gnu`) with `SHA256SUMS.txt`.

### Fixed
- OS-independent iMessage bridge test on Linux CI and non-macOS/Linux `clippy::needless_return` lints.
- Debug-profile frame budget assertion in `perf_virtual` tests.

## [0.1.81] - Legacy TypeScript Release

- Final TypeScript/Node.js release prior to the native Rust rewrite. Archived on the [`legacy-ts`](https://github.com/Abd0r/porcupineai/tree/legacy-ts) branch.
