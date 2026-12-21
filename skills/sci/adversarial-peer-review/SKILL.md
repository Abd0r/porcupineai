---
name: adversarial-peer-review
description: Run a harsh, constructive multi-agent "Reviewer 2" peer review of a paper draft, proof, or experiment suite using parallel subagents (stats critic, prior-art checker, code verifier).
stack: sci
---

# Adversarial Peer Review ("Reviewer 2")

Use this skill before submitting a paper, posting a preprint, or finalizing a technical report. Instead of a single polite pass that agrees with the author, it spawns three specialized, independent critics in parallel via Porcupine's Web of Thoughts (`subagent` with a shared `peerGroup: "peer-review"`) and synthesizes their findings into a rebuttal-ready review report.

## When to Use

- Pre-submission review of a paper draft (`.tex`, `.md`, or `.pdf`), benchmark report, or research memo.
- Stress-testing a claim, ablation table, or statistical result before sharing externally.
- Checking whether code, logged experiment runs, and manuscript numbers actually match.

## Workflow

### 1. Gather the Review Packet

Before spawning critics, locate:
- The manuscript or report file(s) (extract key sections/tables with `literature` `ingest_pdf` if it is a PDF).
- The experiment ledger (`experiments` tool via `capability_search`) and any evaluation scripts/tables.
- The bibliography (`.bib` or `literature` store).

### 2. Spawn 3 Parallel Critics (`peerGroup: "peer-review"`)

Launch all three subagents in parallel in the same turn so they inspect the work independently without anchoring on each other, and can cross-check findings via peer messaging (`@stats-critic`, `@prior-art`, `@code-verifier`):

1. **`@stats-critic` (Methodology & Statistics Critic)**
   - Audit experimental rigor: sample sizes, number of seeds, error bars / confidence intervals, multiple-hypothesis testing corrections, train/val/test leakage, cherry-picked baselines, and hyperparameter tuning asymmetry.
   - Check every claim against logged runs (`experiments` `audit` + `compare`). Flag any single-seed or dirty-git-tree result presented as conclusive.
   - Deliverable: numbered list of **Major** and **Minor** methodological flaws with exact section/table references and concrete fixes.

2. **`@prior-art` (Novelty & Citation Auditor)**
   - Audit every key citation and related-work claim. Use `literature` (`verify` and `snowball`) when network access is available to confirm DOIs, years, titles, and missing high-impact prior art.
   - Identify overstated novelty claims, missing strong baselines from the last 2–3 years, and misattributed findings.
   - Deliverable: verified vs. suspicious citations table + missing baselines/related work list.

3. **`@code-verifier` (Code & Number Consistency Auditor)**
   - Cross-check numbers in manuscript tables/figures against actual scripts, logs, and `experiments` ledger entries.
   - Inspect data loading, evaluation metrics, and ablation flags in code for silent bugs (e.g., off-by-one splits, unnormalized scores, mismatched seeds, or dead ablations).
   - Deliverable: file:line discrepancy list (manuscript claim vs. code/log truth).

### 3. Cross-Examination & Synthesis

Once all three critics report back:
1. Resolve any conflicts between critics (e.g., if `@code-verifier` confirms a baseline bug that explains an anomaly `@stats-critic` flagged).
2. Assign an honest overall recommendation: **Strong Accept / Weak Accept / Borderline / Reject** with confidence (1–5).
3. Present the final structured review using `show_markdown` (and save to `REVIEW.md` if the user asks) with:
   - **Summary of Contributions** (2–3 sentences, neutral)
   - **Fatal / Major Issues (Must Fix Before Submission)** — ranked by severity, each with exact location + actionable fix
   - **Minor Issues & Presentation Gaps**
   - **Citation & Prior-Art Audit**
   - **Reproducibility Checklist** (seeds, git provenance, baselines, code-to-table parity)
   - **Questions for Authors** (3–5 sharpest Reviewer 2 questions)

## Guardrails

- **Never fabricate citations or numbers.** If a citation cannot be verified (e.g. offline), mark it `UNVERIFIED` rather than guessing.
- **Evidence over vibes.** Every major critique must cite a specific section, table, run ID, or `file:line`.
- **Actionable harshness.** Be as tough as a top-tier venue reviewer, but pair every criticism with the exact experiment, derivation, or edit needed to close the gap.
