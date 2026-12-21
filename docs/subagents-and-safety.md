# Subagents, Snapshots & Safety

## Detached Subagent Swarm

- Subagents run **detached** — cancelling the Main Agent does not kill running workers. Use `/kill @<name>` to stop one.
- Workers receive auto-assigned names (`@atlas`, `@nova`, `@quill`, …) and support named profiles (`@explore`, `@architect`, `@reviewer`).
- Depth-2 nesting is supported, with direct live `steer` injection between workers and the Main Agent.
- Subagents share the same compaction, tool limits, and unlimited-turn execution model as the Main Agent. Configure concurrency, default model, and reasoning level in `/settings`.

## Safety Modes & OS Sandboxing

Cycle modes anytime with `Ctrl+M` or `Shift+Tab`:
- **Ask** — confirms shell and file mutations
- **Normal** — applies edits directly, confirms flagged shell commands
- **Auto** — uses a fail-closed LLM gate with circuit breaker and write-then-execute script scanning

OS sandboxing isolates executed commands using **macOS Seatbelt** or **Linux `bwrap`**, combined with a POSIX shell AST policy engine and secret-redacting logs.

## Shadow-Git Snapshots

Porcupine tracks edits in an isolated shadow-git store so your repository's `.git` history stays untouched:
- `/diff` — view changes made during the session
- `/undo` / `/redo` — step backward/forward through file edits
- `/rewind <turn#>` — roll back both conversation history and workspace files

## Remote Discord Bridge

Porcupine includes a real-time Discord Gateway bridge with:
- Live editable tool-activity feeds and 60-second heartbeats
- Compaction notices and reaction feedback
- Full slash-command (`/commands`) control from allowlisted users
