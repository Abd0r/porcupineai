# Commands & Keybindings

## CLI Usage

```bash
# Interactive Cockpit TUI
porcupine

# Authenticate with a provider (OAuth or API key)
porcupine login anthropic
porcupine login openai

# Single-shot headless mode (supports piped stdin)
porcupine -p "Explain crates/porcupine-agent/src/runtime.rs"
git diff | porcupine -p "Review these changes"

# Headless HTTP + SSE/WebSocket server
porcupine serve --port 8787 --token "$PORCUPINE_SERVER_TOKEN"

# Attach a native TUI to a running server
porcupine attach http://127.0.0.1:8787
```

## Keyboard Shortcuts

| Shortcut | Action |
|---|---|
| `Ctrl+M` / `Shift+Tab` | Cycle safety mode (`ASK` / `NORMAL` / `AUTO`) |
| `Shift+R` | Cycle active model's supported reasoning/thinking levels |
| `Ctrl+K` / `Ctrl+P` | Open command palette |
| `Ctrl+F` | Incremental in-transcript search |
| `Ctrl+Enter` | Inject live steering mid-turn |
| `Ctrl+T` / `Ctrl+O` | Toggle thinking / tool-card expansion |
| `Ctrl+B` | Cycle HUD layout (`cockpit` / `compact` / `minimal`) |
| `Ctrl+G` | Edit prompt in `$VISUAL` / `$EDITOR` |
| `Ctrl+V` | Attach clipboard image (vision models) |
| `!cmd` / `!!cmd` | Run inline shell command (`!!` stays local-only) |

## Slash Commands

### Models, Appearance & Tokens
- `/model` — switch provider or model (registry auto-syncs from `models.dev`)
- `/thinking` — set reasoning/thinking effort
- `/theme` — switch between Ember Neon and 7 high-contrast themes
- `/settings` — configure auto-compaction, subagent limits, and defaults
- `/tokens` — inspect live context usage and prompt-cache hit diagnostics
- `/compact` — summarize older turns to reclaim context

### Sessions & Snapshots
- `/new` / `/resume` / `/tree` — manage SQLite-backed sessions
- `/undo` / `/redo` / `/diff` / `/rewind <turn#>` — shadow-git rollback of both history and files (leaves your `.git` untouched)
- `/init` — scaffold a starter `AGENTS.md` in the current workspace
- `/trust` — trust the current workspace so project `AGENTS.md` and `.porcupine/skills/` load

### Agents, MCP & Automation
- `/subagents` — list active/recent detached subagents
- `/kill @<name>` — stop a specific subagent
- `/mcp` — connect, inspect, or refresh OAuth MCP servers
- `/skill:<name>` — invoke an installed `SKILL.md` skill
- `/tasks` / `/remind` — manage scheduled persistent tasks
- `/proactive` — manage periodic `HEARTBEAT.md` check-ins
- `/trigger` — configure event-driven file/cmd/MCP triggers
- `/memory` / `/learning` — inspect durable memory (`USER.md`, `MEMORY.md`, `LEARNING.md`)
- `/help` — show all commands in the TUI
