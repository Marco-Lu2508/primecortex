# Learning system — what is implemented, what is heuristic, what is not

Stand: 2026-12-10 (`main` @ `4288b2d` + wave-6 sandbox commit
`295e92a` + wave-6.5 continual-harness commit on `feat/pc6-sandbox`).
Every row names the file/class that implements the claim. Paper
references are cited as design lineage, **not** as measured results:
PrimeCortex has **no cross-harness benchmark numbers** against
Hermes/Prime/Claude Code/Codex/pi (see `docs/BENCHMARKS.md` for what
was actually measured locally).

## The continual harness `H = (ρ, G, K, M)`

Prime Agent models the harness as `H = (prompts ρ, subagents G,
skills K, memory M)` with a CRUD surface per component, an immutable
base prompt, a two-phase `/refine` pipeline, and a full audit trail
(arXiv:2608.23552, as researched 2026-12-10). PrimeCortex implements
that shape in `primecortex-core::harness` (`HarnessState`):

| Component | Storage (`<data-dir>/harness/`) | API |
|---|---|---|
| ρ₀ base prompt (immutable) | `base-prompt.md` (written once at init) | `base_prompt()` read-only; **every** mutation path refuses `ComponentKind::BasePrompt` (`PermissionDenied`) |
| ρ prompt notes | `prompts/<slug>.md` | `create/read/update/delete_prompt_note` (+ generic `create/read/update/delete`) |
| M memory | `memory.json` (key → text) | `create/read/update/delete_memory`, `list_memory` |
| K skills | `skills/<name>/SKILL.md` | `create/read/update/delete_skill`, `list_skills` (raw text; parse via `primecortex_skills::format`) |
| G subagent specs | `subagents.json` (label → `{label, goal, timeout_seconds?}`) | `create/read/update/delete_subagent`, `list_subagents` |

- **Audit:** every mutation appends one `AuditEntry` to
  `harness/audit.jsonl` (`id` = `audit-<seq>`, `kind`, `op`, `key`,
  `trigger`, `outcome`, `before`, `after`, `timestamp`). A mutation
  without a non-empty trigger is refused.
- **Rollback:** `rollback(audit_id, trigger)` restores the entry's
  `before` value (or removes the entry when `before` is `None`) and
  audits the rollback itself. Rollback restores *data*; it does not
  un-run agent turns that already consumed a mutated component.
- **CLI:** `primecortex harness list|show <kind> [key]|rollback
  <id>|audit`.
- **`/refine` pipeline** (`primecortex-core::refine`): the **plan**
  phase is one reflector-role turn (`REFLECTOR_SYSTEM`) proposing the
  smallest relevant edit in a strict `REFINE-EDIT:` block — nothing
  is applied. The **apply** phase runs at the next turn boundary and
  applies exactly the proposed edit through the audited CRUD
  (trigger `refine:apply`). An unparseable reply proposes nothing
  (honest no-op, CLI exits 1). Plan/apply are separate audit-visible
  phases; the plan text is preserved on the `Refiner`.
  CLI: `primecortex refine [--focus TEXT]`.

## RLM (Recursive Language Models) — `programmatic`

RLM treats context as a program variable with a persistent REPL,
subagents as function calls (`rlm.spawn(...)`), and states plainly
that it is **not** a security sandbox. PrimeCortex implements that
shape as the `programmatic` tool (`primecortex-tools::builtins::programmatic`):

- A persistent `python3 -u` REPL process per agent session (variables
  survive across calls; sessions keyed by session id like the PTY
  shell). No local `python3` ⇒ honest `Unsupported`, nothing spawned.
- `rlm.spawn(kind, task)` queues a spawn request in Python; the Rust
  host drains it after the call and reports it in the tool output
  (`spawns`). Honest limit: Python-side `spawn` does not execute a
  subagent synchronously — spawning is host work.
- `rlm.harness_create/read/update/delete/list(kind, key[, value])`
  round-trips JSON-lines requests to the Rust host, which applies
  them against the same harness files (audited, trigger
  `rlm:programmatic`; the tools crate sits below core in the crate
  graph, so a local bridge speaks the identical layout/audit shape).
- **No sandbox:** scrubbed env + temp CWD only, approval-gated, no
  kernel isolation — exactly the caveat Prime states for RLM.
  Restarting a dead REPL loses variables (reported via
  `restart_note`, never faked).

## Learning mechanisms vs. papers

| Idea (paper) | Where it lives here | Heuristic or LLM? | Status |
|---|---|---|---|
| Memory streams + reflection (Generative Agents, Park et al. 2023) | `primecortex-memory` (SQLite/FTS5 hybrid recall + graph edges) | Heuristic ranking (FTS relevance + recency decay + stored confidence + tag overlap, `rank.rs`) | Implemented as retrieval; **no vector ranking in the CLI recall path and no contradiction decay** — the graph edge store (`supports/contradicts/supersedes/…`) exists in the crate but is not fed into recall ranking or exposed in the CLI |
| OS/abstraction tiers (MemGPT, Packer et al. 2023) | Session store (`primecortex-core::session_store`, SQLite) + compaction (`compaction.rs`: truncation + optional LLM summarization over a token budget) | Mixed: truncation is heuristic; summarization is LLM-driven when a compactor is attached | Implemented (two tiers: durable transcript + budget compaction); no paging/self-managed tier policy like MemGPT |
| Reflexion (Shinn et al. 2023): verbal self-critique fed to the next attempt | `primecortex-core::refine` reflector turn (`REFLECTOR_SYSTEM`) | **LLM-driven** (the reflector is a model turn) | Implemented for *harness* edits (smallest-edit proposals, audited); not a general per-task retry loop |
| ExpeL (Zhao et al. 2023): extract/compare insights from trajectories | `primecortex-skills::lifecycle::extract_candidate` | **Heuristic** (transcript-pattern extraction, not model-assisted) | Implemented as candidate extraction from transcripts; model-assisted distillation does **not** exist |
| ACE (Agentic Context Engineering, 2025): evolving playbooks/context | Continual harness `H` above (ρ/G/K/M CRUD + `/refine`) | Mixed: edits are LLM-proposed (reflector), application is deterministic/audited | Implemented as audited playbook evolution with rollback; no benchmarked ACE-style gains claimed |
| Voyager (Wang et al. 2023): skill library with verification-gated promotion | `primecortex-skills` (`SKILL.md` format, candidate→active lifecycle, `PROMOTION_THRESHOLD = 0.7`, `promote_if_better`) | Heuristic gate (eval score ≥ 0.7 must beat the incumbent) | Implemented; `eval_score` comes from the caller/eval harness, not from self-verification against an environment |
| Self-Refine (Madaan et al. 2023): iterative self-feedback loops | `primecortex-core::refine` (plan → apply at turn boundary) | LLM-driven proposal, deterministic apply | Implemented as the two-phase pipeline above (single proposal per refine; no multi-round self-loop) |
| Prime continual harness (arXiv:2608.23552) | `primecortex-core::harness` + `refine` | Mixed (see ACE row) | CRUD + immutable ρ₀ + audit + rollback-by-id + two-phase refine implemented and tested |
| RLM (Prime) | `programmatic` tool | Deterministic host REPL; subagents are host-drained queue entries | Implemented as described; **explicitly not a sandbox** |

## What is heuristic vs. LLM-assisted (summary)

- **Deterministic/heuristic:** hybrid recall ranking weights, skill
  keyword matching (`keyword_score`), candidate extraction,
  promotion threshold (0.7), guardrail step/repeat caps, compaction
  truncation, heartbeat due-math, scheduler catch-up policies.
- **LLM-driven:** the reflector turn in `/refine` (proposes the edit;
  the *apply* is deterministic and audited), optional compactor
  summarization, and of course the agent loop itself.
- **Absent (honest gaps):** model-assisted skill distillation,
  per-project skill scoping, vector-embedding ranking in the default
  recall path (an embedder exists in `primecortex-provider::embeddings`
  with `--vector` opt-in; it is not the default), contradiction decay,
  graph-edge-fed recall, multi-round self-refine loops, and any
  measured cross-harness benchmark.

## Benchmark honesty

`docs/BENCHMARKS.md` records only locally measured numbers (cold-start
medians on a shared host, offline eval harness scores against the
fake provider). There are **no** speed/pass-rate/token comparisons
against Hermes, Prime, Claude Code, Codex or pi, and the paper
references above describe *design lineage*, not verified advantage.
