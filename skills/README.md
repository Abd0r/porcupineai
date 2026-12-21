# Bundled Skills Library

Reusable `SKILL.md` playbooks exported from the original Porcupine TypeScript repository (`legacy-ts`).

Porcupine discovers skills automatically from:
- **Global:** `~/.porcupine-rs/skills/**`
- **Workspace (after `/trust`):** `<workspace>/.porcupine/skills/**`

Invoke any installed skill explicitly with `/skill:<name>`.

## Quick Install

Copy all skills globally:

```bash
mkdir -p ~/.porcupine-rs/skills
cp -R skills/* ~/.porcupine-rs/skills/
```

Or install only the categories/skills you want (keeps your prompt index lean):

```bash
mkdir -p ~/.porcupine-rs/skills
cp -R skills/coding skills/debug skills/vcs ~/.porcupine-rs/skills/
```

## Categories (18 categories, 75 skills)

- `build/` — CI, build, and test loops
- `coding/` — planning, TDD, code review, incremental implementation, anti-slop, hardening
- `computer/` — native UI control and sandboxed browser workflows
- `data/` — structured data and data hygiene
- `debug/` — systematic debugging and repro-fix workflows
- `discovery/` — codebase discovery
- `docs/` — documentation craft, diagram design, adaptive GUI/learning
- `filesystem/` — safe file operations
- `meta/` — auto mode, memory hygiene, project hygiene, self-improvement, skill crafting, subagents
- `ml/` — Hugging Face Hub/Datasets/Spaces/Training and evals
- `orchestration/` — autonomous delegation
- `reasoning/` — problem solving and root-cause analysis
- `safety/` — sandboxing and secure coding
- `sci/` — literature review, arXiv/HF papers, benchmarks, reproducible experiments, peer review
- `shell/` — shell craft
- `vcs/` — git basics and GitHub PR/issue/review workflows
- `web/` — deep research and web search
- `webdev/` — frontend, API design, migrations, auth, performance, accessibility, observability
