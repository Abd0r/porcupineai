# Development

See [AGENTS.md](https://github.com/Abd0r/porcupine/blob/main/Porcupine/AGENTS.md) for additional guidelines.

## Setup

```bash
git clone https://github.com/Abd0r/porcupine.git
cd porcupine
cd Porcupine
npm install
npm run build
```

Run from source:

```bash
/path/to/porcupine/porcupine-test.sh
```

The script can be run from any directory. Porcupine keeps the caller's current working directory.

## CLI boot

`porcupine --version` / `-v` prints `VERSION` from `src/cli.ts` and exits before importing `main.ts`. `--help` / `-h` dynamic-imports `printHelp` only. Full boot still loads `main.ts`, then dynamic-imports the mode that actually runs (`interactive`, `print`, `rpc`, `serve`) plus one-shot paths (session picker, package/config/update, HTML export, list-models).

Extension `virtualModules` (TypeBox, `@porcupineai/ai`, TUI, coding-agent barrel) live in `src/core/extensions/virtual-modules.ts` and load only when jiti needs them (Bun binary or TypeScript source). Compiled Node uses aliases and does not evaluate that module on startup.

## Forking / Rebranding

Configure via `package.json`:

```json
{
  "piConfig": {
    "name": "porcupine",
    "configDir": ".porcupine"
  }
}
```

Change `name`, `configDir`, and `bin` field for your fork. Affects CLI banner, config paths, and environment variable names.

## Path Resolution

Three execution modes: npm install, standalone binary, tsx from source.

**Always use `src/config.ts`** for package assets:

```typescript
import { getPackageDir, getThemeDir } from "./config.js";
```

Never use `__dirname` directly for package assets.

## Debug Command

`/debug` (hidden) writes to `~/.porcupine/agent/porcupine-debug.log`:
- Rendered TUI lines with ANSI codes
- Last messages sent to the LLM

## Testing

```bash
./test.sh                         # Run non-LLM tests (no API keys needed)
npm test                          # Run all tests
npm test -- test/specific.test.ts # Run specific test
```

## Project Structure

```
packages/
  ai/           # LLM provider abstraction
  agent/        # Agent loop and message types
  tui/          # Terminal UI components
  native/       # Optional Rust N-API addon (@porcupineai/native)
  core-rs/      # porcupine-rs binary (Rust TUI + RPC bridge)
  coding-agent/ # CLI and interactive mode
```

See [packages/native/README.md](../../native/README.md) and [packages/core-rs/README.md](../../core-rs/README.md). Set `PORCUPINE_DISABLE_NATIVE=1` to keep the TypeScript paths.
