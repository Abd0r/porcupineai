# MCP Connectors & Skills

## OAuth MCP Connectors

Porcupine includes a built-in catalog of 20 MCP connectors (Gmail, Google Calendar, Google Drive, Notion, GitHub, Linear, Slack, Postgres, Supabase, Cloudflare, Stripe, Playwright, Figma, and more) with RFC 9728/8414 OAuth + PKCE support.

- Run `/mcp` inside the TUI to browse, authenticate, and manage connectors.
- Connected MCP servers automatically refresh OAuth tokens and sync a matching `mcp-<name>/SKILL.md` into `~/.porcupine-rs/skills/`.
- Custom servers can also be configured via layered `mcp.json` files.

### Deferred Tool Loading

To keep requests fast and preserve prompt-cache hits, specialized and MCP tools are registered in **deferred mode**:
1. The system prompt carries only a compact index of deferred tool names.
2. The agent calls `capability_search` with a keyword to fetch exact parameter schemas.
3. The agent executes the chosen tool via `invoke_tool`.

## Skills (`SKILL.md`)

Porcupine discovers `SKILL.md` files from:
- **Global:** `~/.porcupine-rs/skills/**`
- **Workspace (after `/trust`):** `<workspace>/.porcupine/skills/**`

Invoke a skill explicitly with `/skill:<name>`. When you install the optional built-in skills from `skills/`, see `skills/README.md` for quick-install commands.

## Optional Context & Memory Files

Porcupine works out of the box using its compiled-in system prompt. If you want to customize behavior, it automatically loads:
- **Global identity (`~/.porcupine-rs/`):** `AGENTS.md`, `PERSONALITY.md`, `PROMPT.md` *(optional)*
- **Workspace (after `/trust`):** `AGENTS.md`, `CLAUDE.md`, `SYSTEM.md`, `APPEND_SYSTEM.md`, `.porcupine/AGENTS.md` *(optional)*
- **Durable memory (`~/.porcupine-rs/memory/`):** `USER.md`, `MEMORY.md`, `LEARNING.md` *(always loaded)*
