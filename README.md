<p align="center">
  <img src="assets/porcupine-demo.gif" alt="PORCUPINE — Native Rust AI Agentic Harness Live TUI Demo" width="100%">
</p>

<p align="center">
  <strong>A blazing-fast, pure-Rust terminal AI agentic harness.</strong>
</p>

Cold starts in **~5 ms**, renders at **120 FPS**, and ships as a single native binary with zero Node.js/Python runtime overhead — built for daily-driver coding, autonomous research, multi-agent orchestration, MCP connectors, and remote Discord control.

---

## Highlights

- **Native 120 FPS Cockpit TUI**: Ember Neon + 7 curated high-contrast Obsidian & Alabaster themes (`/theme`), live markdown & syntax highlighting, diff coloring, mouse drag/word/line selection, draggable scrollbar, `Ctrl+K` command palette, `Ctrl+F` transcript search, `@file` fuzzy mentions, inline `!cmd`/`!!cmd`, `Ctrl+G` external `$EDITOR`, and `Ctrl+V` clipboard image paste.
- **Multi-Provider & Auto-Syncing Model Registry**: Supports Anthropic (API key + Claude OAuth), OpenAI (Chat + Responses + Codex), Google Gemini, DeepSeek, Groq, Mistral, xAI, OpenRouter, OpenCode, and 30+ catalog providers — automatically syncing new models and reasoning modes from `models.dev` in the background every 6 hours.
- **Aggressive Token Optimization & Prompt Caching**: Byte-frozen system prompt prefix, rolling Anthropic/OpenAI/Gemini prompt caching, deferred tool loading (`capability_search` + `invoke_tool`), 100k hysteresis ceiling + LLM checkpoint summarization, automatic context-overflow recovery, and `/tokens` live cache diagnostics.
- **Unlimited-Step Subagent Swarm**: Detached subagents that survive Main Agent cancellation (`/kill @<name>` to stop), 12 auto-assigned names (`@atlas`, `@nova`, `@quill`, …), named profiles (`@explore`, `@architect`, `@reviewer`), depth-2 nesting, direct live `steer` injection between workers & Main Agent, and configurable concurrency/model/thinking in `/settings`.
- **Fearless Workspace Snapshots**: Shadow-git `/undo`, `/redo`, `/diff`, and `/rewind <turn#>` that roll back both conversation history and disk files without touching your `.git` repository.
- **MCP Ecosystem & OAuth**: 20-connector built-in catalog (Gmail, Google Calendar/Drive, Notion, GitHub, Linear, Slack, Postgres, Supabase, Cloudflare, Stripe, Playwright, Figma, …) with RFC 9728/8414 OAuth + PKCE + automatic `SKILL.md` syncing, layered `mcp.json` support, and hardline SQL/shell/credential guards.
- **Always-On Proactivity, Triggers & Discord Bridge**: `HEARTBEAT.md` periodic check-ins (`/proactive`), event-driven file/cmd/MCP triggers (`/trigger`), scheduled persistent tasks (`/tasks`, `/remind`), and a real-time Discord Gateway bridge with live editable tool-activity feeds, 60s heartbeats, compaction notices, reactions, and full `/commands` support.
- **Safety & OS Sandboxing**: POSIX shell AST policy engine, `Ask | Normal | Auto` modes (`Ctrl+M` / `Shift+Tab`), fail-closed LLM auto-gate with circuit breaker + write-then-execute script scanning, macOS Seatbelt / Linux `bwrap` network-isolated sandboxing, and secret-redacting logs.

---

## Install

### Prebuilt Binary (macOS & Linux)

```bash
curl -fsSL https://raw.githubusercontent.com/Abd0r/porcupineai/main/install.sh | sh
```

This downloads the latest release tarball (`aarch64-apple-darwin`, `x86_64-apple-darwin`, or `x86_64-unknown-linux-gnu`), verifies `SHA256SUMS.txt`, and installs `porcupine` into `~/.local/bin/porcupine`. You can also grab archives directly from [GitHub Releases](https://github.com/Abd0r/porcupineai/releases/latest).

### Build from Source

Requires Rust 1.85+ (`rustup`).

```bash
git clone https://github.com/Abd0r/porcupineai.git
cd porcupineai
cargo install --path crates/porcupine-cli --locked
```

This installs the `porcupine` binary into `~/.cargo/bin/porcupine`.

### Quick Start

```bash
# Authenticate with your provider (OAuth or API key)
porcupine login anthropic
porcupine login openai

# Launch the interactive Cockpit TUI
porcupine

# Single-shot headless mode (supports piped stdin)
porcupine -p "Explain crates/porcupine-agent/src/runtime.rs"
git diff | porcupine -p "Review these changes"

# Start the headless HTTP + WebSocket server (optional --token auth)
porcupine serve --port 8787 --token "$PORCUPINE_SERVER_TOKEN"

# Attach a native TUI to a running server
porcupine attach http://127.0.0.1:8787
```

---

## Essential Keybindings & Commands

| Shortcut | Action |
|---|---|
| `Ctrl+M` / `Shift+Tab` | Cycle safety mode (`ASK` / `NORMAL` / `AUTO`) |
| `Shift+R` | Cycle active model's supported reasoning/thinking levels |
| `Ctrl+K` / `Ctrl+P` | Command palette |
| `Ctrl+F` | Incremental in-transcript search |
| `Ctrl+Enter` | Inject live steering mid-turn |
| `Ctrl+T` / `Ctrl+O` | Toggle thinking / tool-card expansion |
| `Ctrl+B` | Cycle HUD layout (`cockpit` / `compact` / `minimal`) |
| `Ctrl+G` | Edit prompt in `$VISUAL` / `$EDITOR` |
| `Ctrl+V` | Attach clipboard image (vision models) |
| `!cmd` / `!!cmd` | Run inline shell command (`!!` stays local-only) |

Common slash commands: `/model`, `/thinking`, `/theme`, `/settings`, `/tokens`, `/compact`, `/new`, `/resume`, `/tree`, `/undo`, `/redo`, `/diff`, `/rewind`, `/mcp`, `/subagents`, `/kill @name`, `/tasks`, `/remind`, `/proactive`, `/trigger`, `/learning`, `/memory`, `/help`.

---

## Workspace Architecture

```text
crates/
├── porcupine-core      # Shared types, config, models, events, errors
├── porcupine-ai        # Multi-provider streaming engine, SSE, models.dev catalog
├── porcupine-auth      # OAuth PKCE/Device-Code, 0600 auth store, secret redaction
├── porcupine-sandbox   # POSIX shell AST parser, policy engine, Seatbelt/bwrap
├── porcupine-storage   # SQLite WAL + FTS5 session store, shadow-git snapshots
├── porcupine-tools     # Core tools, LSP, repo_map, bg shell, MCP bridge, tasks
├── porcupine-agent     # Agent runtime, compaction, subagents, distiller, auto-gate
├── porcupine-tui       # 120 FPS hand-rolled ratatui Cockpit HUD
├── porcupine-server    # Axum HTTP/SSE/WS server, MCP client/OAuth/catalog, Discord/bridges
└── porcupine-cli       # `porcupine` binary, TUI loop, serve, attach, macOS daemon
```

---

## Documentation

- [Docs Index](docs/README.md) · [Commands & Keybindings](docs/commands.md) · [MCP & Skills](docs/mcp-and-skills.md) · [Subagents & Safety](docs/subagents-and-safety.md)

## License

MIT © 2026 Syed Abdur Rehman
