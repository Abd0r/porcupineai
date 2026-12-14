<p align="center">
  <img src="https://raw.githubusercontent.com/Abd0r/porcupineai/main/Porcupine/packages/coding-agent/assets/porcupine-banner.png" alt="Porcupine" width="720" />
</p>

<p align="center">
  <a href="https://github.com/Abd0r/porcupineai/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/Abd0r/porcupineai/ci.yml?branch=main&style=flat-square&label=CI&labelColor=1C1C1F" alt="CI" /></a>
  <a href="https://www.npmjs.com/package/@porcupineai/porcupineai"><img src="https://img.shields.io/npm/v/@porcupineai/porcupineai?style=flat-square&label=npm&labelColor=1C1C1F&color=FF7A33" alt="npm version" /></a>
  <a href="https://www.npmjs.com/package/@porcupineai/porcupineai"><img src="https://img.shields.io/npm/dt/@porcupineai/porcupineai?style=flat-square&label=downloads&labelColor=1C1C1F&color=3F3F46" alt="npm downloads" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-FF7A33?style=flat-square&labelColor=1C1C1F" alt="MIT License" /></a>
  <a href="https://github.com/Abd0r/porcupineai"><img src="https://img.shields.io/github/stars/Abd0r/porcupineai?style=flat-square&label=stars&labelColor=1C1C1F&color=FF7A33" alt="GitHub stars" /></a>
</p>

<h3 align="center">The fast, token-efficient open-source terminal AI agent built for safe autonomy.</h3>

<p align="center">
  <a href="#quick-start"><strong>Quick start</strong></a> ·
  <a href="#efficiency">Efficiency</a> ·
  <a href="#autonomy-and-safety">Safety</a> ·
  <a href="#evaluation">Evaluation</a> ·
  <a href="#documentation">Docs</a>
</p>

<p align="center">
  Built on <a href="https://github.com/earendil-works/pi">Pi</a> (MIT).
</p>

---

## Quick start

Requires **Node.js 22.19+**.

```bash
npm install -g @porcupineai/porcupineai
porcupine
```

Inside the TUI, connect a provider (Cline offers a free route) and pick a model:

```text
/login cline
/model
```

<details>
<summary><strong>Build from source</strong></summary>

```bash
git clone https://github.com/Abd0r/porcupineai.git
cd porcupineai/Porcupine
npm install --ignore-scripts
npm run build
npm link
```

</details>

## What makes Porcupine different

- **Safe, tunable autonomy** — Switch between **Ask**, **Normal**, and **Auto** (`/modes`) without conflating reasoning effort (`/reasoning`, `/adaptive`) with permissions. Hardline destructive commands stay blocked in every mode.
- **Engineered for efficiency** — Under **10K Turn-0 tokens** with all 16 default tools active, **<4K tokens** across 20-turn tool history via turn-aware micro-compaction, day-stable provider prompt caching, and compiled protocol codecs.
- **Parallel sub-agents & Web of Thoughts** — Delegate isolated work to background workers (up to 3 concurrent by default, hard step budgets, live steering via `send_to_subagent`, instant report injection).
- **One session, any surface** — Terminal TUI (Ember Neon default dark theme), Telegram/Discord/iMessage allowlist-gated bridges, `porcupine serve` HTTP/SSE API, `--headless` CI mode, RPC/JSONL, and Node.js SDK.
- **Always-fresh models & open ecosystem** — Built-in model lists auto-update in the background via `models.dev` (single coalesced fetch, 0 ms startup cost, offline fallback). Extend via 18 capability stacks, `SKILL.md` skills, MCP, and TypeScript extensions.

## Efficiency

| Layer | Design | Measured result |
|---|---|---|
| **Turn-0 context** | Deduplicated prompt/tool prose, compact JSON schemas, bounded `AGENTS.md` with heading outlines | **~9,019 tokens** with all 16 default tools (**-59%**) |
| **20-turn tool history** | Turn-aware 2-tier micro-compaction + duplicate-read dedup (keeps latest turn, parallel reads, errors, and disk JSONL lossless) | **~3,746 tokens** (**-90.9%** vs ~41K raw) |
| **Prompt caching** | Day-stable system prefix + read-only `capability_search` + native Anthropic, OpenAI/Azure, Bedrock, and Mistral caching | High cross-turn & cross-session cache hits |
| **Runtime & protocol** | Compiled TypeBox codecs, Node 22 V8 compile cache, `mtime`-cached skills, `O(1)` session resume | **3.9×–4.9×** faster CBOR, **-37.6%** warm boot, `0.78 ms` resume |

## Autonomy and safety

| Mode | Behavior |
|---|---|
| **Ask** | Confirms every shell command and file mutation |
| **Normal** | Runs safe ops and direct edits; confirms flagged shell actions |
| **Auto** | Works autonomously with a fail-closed LLM safety gate on flagged shell actions |

Porcupine runs native-first with your local permissions (project trust is not a sandbox). Use `/sandbox on` for a Gondolin micro-VM, or Docker/OpenShell for isolated runs. See [Security](Porcupine/packages/coding-agent/docs/security.md).

## Evaluation

| Suite | Result | Details |
|---|---:|---|
| **Aider Polyglot** | **194/225 (86.2%)** | 6 languages, hidden tests restored post-run · [Results](benchmarks/polyglot/README.md) |
| **Terminal-Bench 2.1** | **45/54 clean passes** | 35/89 unscored due to benchmark-rig failures · [Results](benchmarks/tbench/README.md) |

*Measured with DeepSeek V4 Flash through the Porcupine harness.*

## Documentation

- **Getting started:** [Quickstart](Porcupine/packages/coding-agent/docs/quickstart.md) · [Usage](Porcupine/packages/coding-agent/docs/usage.md) · [Providers](Porcupine/packages/coding-agent/docs/providers.md) · [llama.cpp](Porcupine/packages/coding-agent/docs/llama-cpp.md)
- **Capabilities:** [Stacks](Porcupine/packages/coding-agent/docs/stacks.md) · [Sub-agents](Porcupine/packages/coding-agent/docs/subagents.md) · [Browser](Porcupine/packages/coding-agent/docs/browser.md) · [MCP](Porcupine/packages/coding-agent/docs/mcp.md) · [Skills](Porcupine/packages/coding-agent/docs/skills.md) · [Extensions](Porcupine/packages/coding-agent/docs/extensions.md)
- **Surfaces & config:** [Messaging](Porcupine/packages/coding-agent/docs/messaging.md) · [Server API](Porcupine/packages/coding-agent/docs/server.md) · [SDK](Porcupine/packages/coding-agent/docs/sdk.md) · [Themes](Porcupine/packages/coding-agent/docs/themes.md) · [Settings](Porcupine/packages/coding-agent/docs/settings.md) · [Full index](Porcupine/packages/coding-agent/docs/index.md)

## Contributing & License

Contributions welcome — see [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md). Released under the [MIT License](LICENSE).

<p align="center">
  <a href="https://github.com/Abd0r/porcupineai">GitHub</a> ·
  <a href="https://www.npmjs.com/package/@porcupineai/porcupineai">npm</a> ·
  <a href="https://github.com/Abd0r/porcupineai/releases">Releases</a> ·
  <a href="https://x.com/SyedAbdurR2hman">@SyedAbdurR2hman</a>
</p>
