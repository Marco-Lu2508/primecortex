# Learning system — what is implemented, what is heuristic, what is not

Stand: 2026-12-10 (`main` @ `4288b2d` + wave-6 sandbox commit
`295e92a` + wave-6.5 continual-harness commit on `feat/pc6-sandbox`).
Every row names the file/class that implements the claim. Paper
references are cited as design lineage, **not** as measured results:
PrimeCortex has **no cross-harness benchmark numbers** against
Hermes/Prime/Claude Code/Codex/pi (see `docs/benchmarks/HISTORY.md` for what
was actually measured locally).

## Learning in the app (`primecortex-core::experience`)

The web and desktop app learn from every turn that did some work or in
which the person wrote more than a word or two. `PRIMECORTEX_LEARNING=0`,
`learning = false` in the routing config, or the switch in the settings
(`learn_from_chats`) turn it off. The command line stays opt-in.

- **Input:** the request, the answer, and one line per tool call with
  whether it worked. Page and file contents are not included. Lines that
  may contain credentials are left out.
- **Model:** the one selected in the chat, or `PRIMECORTEX_SIDE_MODEL`.
  One call per turn, in the background.
- **Output:** up to 5 entries of kind `fact`, `preference` or `procedure`.
  Known entries are shown to the model, so that it replaces instead of
  repeating them.
- **Pages cannot pose as the person:** in a chat with outside content a
  `preference` only counts when the person's own messages contain it
  (word overlap, a heuristic); otherwise it is stored as a `fact`.
- **Old chats:** `POST /api/memory/learn` reads up to 40 chats per run,
  each once (`learned-chats.json`). Only on request, because each costs a
  model call.
- **Measured:** use of knowledge from earlier chats, see "Learning from
  chats" in `docs/BENCHMARKS.md`. Not measured: the effect over weeks.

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
| ExpeL (Zhao et al. 2023): extract/compare insights from trajectories | `primecortex-memory` (`expel.rs`: pool + insights) + `primecortex-skills::lifecycle::extract_candidate` | **Heuristic** on the production turn path (deterministic pool summary + pair template); model-assisted distillation only via `skills extract` with a real reviewer provider | Implemented as candidate extraction from transcripts; the post-turn pool/insight path is wired in the agent loop (see wave-6.5 section below) |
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
- **Absent (honest gaps):** per-project skill scoping in the
  turn-injection path applies skills by keyword score in the
  session cwd (scope filtering itself exists in the registry),
  vector-embedding ranking in the default
  recall path (an embedder exists in `primecortex-provider::embeddings`
  with `--vector` opt-in; it is not the default), contradiction decay,
  graph-edge-fed recall, multi-round self-refine loops, and any
  measured cross-harness benchmark. (Model-assisted skill
  distillation exists since the pc8-learning wiring: `skills extract`
  with a real reviewer provider; the fake wire honestly falls back
  to the heuristic extractor.)

## Benchmark honesty

`docs/benchmarks/HISTORY.md` records only locally measured numbers (cold-start
medians on a shared host, offline eval harness scores against the
fake provider). There are **no** speed/pass-rate/token comparisons
against Hermes, Prime, Claude Code, Codex or pi, and the paper
references above describe *design lineage*, not verified advantage.

---

## Wave 6.5 core learning systems (merged documentation)

# PrimeCortex learning systems (wave 6.5)

What is implemented, where it lives, what is heuristic, and what is
model-assisted. Everything here is covered by fake-provider tests
(no live models, no network beyond loopback fixtures); the claims
below were checked against the tree.

## Production wiring (all turn paths)

`attach_learning` in `crates/primecortex-cli/src/main.rs` attaches the
learning layer at the central agent-construction points, so every
path behaves the same:

`run` / `repl` / `build_agent`, `tui` (agent factory),
`acp`/`serve`, `schedule run`, `wave`, `goal`
(via `flags_agent_config` + `attach_learning`); `eval` only takes a
paging budget when explicitly requested (below).

- **Reflections**: the invocation's session store
  (`sessions.db`, `reflections` table) becomes the episodic buffer;
  the reflector provider is the Reviewer role resolved through the
  SAME routing path as the worker (`pick_provider_for_role`, so
  `--fake` uses the fake wire — never a live model in tests).
- **Playbook**: loaded once per invocation from the memory store
  (`load_playbook`, tag `playbook`); an empty playbook renders no
  section (bit-stable for users without entries).
- **Skills (Voyager injection)**: `attach_learning` loads the
  skill registry from `<data>/skills` (the same dir the `skills`
  commands read) into `AgentConfig::skill_registry` — attached
  only when non-empty. At turn start the agent selects the top-3
  active skills for the user prompt in the session cwd
  (`top_skills_hybrid(prompt, cwd, 3, None)`) and renders
  progressive disclosure into the system prompt: name +
  description for all three, FULL instructions only for a top-1
  scoring ≥ 0.5, per-description cap 240 chars, whole section
  hard-capped at 6000 chars (`render_turn_skills`). No match (or
  a broken SKILL.md, which leaves injection off for the
  invocation) renders nothing — bit-stable.
- **ExpeL pool + ACE curator (post-turn)**: every non-cancelled
  turn with a memory store pools one success/failure trajectory
  (`pool_add`, compact deterministic summary — no provider call,
  so fake/scripted replies cannot become pool material). When
  the pool for the task then holds both a success and a failure
  entry, one deterministic insight is persisted via
  `apply_insight_op(Add)` (deduped against the store by
  normalized text). When the stored playbook reports
  `needs_refine`, the ACE curator cycle runs post-turn with
  candidates from the deterministic `distill_lessons` fallback
  (`provider = None` — merge/prune only, no extra LLM call).
  Both are best-effort: errors never fail the turn, cancelled
  turns skip everything.
- **Paging**: `--page-budget N` / `$PRIMECORTEX_PAGE_BUDGET`
  (estimated tokens, > 0). Composes BEFORE compaction folding;
  compaction signatures are unchanged.
- **Opt-in (default off)**: `--learning`, `PRIMECORTEX_LEARNING=1|true|on|yes`, or config `learning = true`; `PRIMECORTEX_LEARNING=0|false|off|no` forces off. Reflection fires only on verified signals and never persists fake/heuristic text.
  disables reflections, playbook, ExpeL pooling,
  curation and paging for the invocation. Skill *injection* is
  not learning output and stays on regardless: the registry from
  `<data>/skills` attaches whenever it is non-empty (skill
  distillation/creation via `skills extract` stays behind the
  opt-in paths that already gate it).
- **Eval exception**: `primecortex eval` stays bit-stable by default
  (no reflections/playbook — scores must not depend on run history);
  it only applies a paging budget when one is explicitly configured.
- **Honest limits of the wiring**: skill retrieval on the turn
  path is keyword scoring only (the hybrid embedding blend exists
  but no embedder vectors are wired into turn start); the
  injection caps above are the only bound — a top-1 skill at the
  cap can crowd out the name/description lines of ranks 2–3
  (hard truncation cuts the tail). The playbook rendered at turn
  start is the per-invocation snapshot loaded at attach time;
  post-turn curation writes the store and takes effect from the
  next invocation (long-lived `repl`/`tui` sessions keep their
  snapshot until restart). ExpeL insights need a success AND a
  failure entry under the same task slug (derived from the first
  user message) — a stream of only-successful turns pools but
  never insights. All of this is covered by fake-provider tests
  only; there is **no live-model quality evidence** for
  extraction, distillation or injection effectiveness.

## 1. Episodic reflection buffer (Reflexion)

`crates/primecortex-core/src/reflect.rs` + `reflections` table in
`session_store.rs` (`session_id, trigger, trigger_json, text,
evidence_json, created_at`).

- After every non-cancelled turn with a known outcome, the
  `Reflector` (Reviewer provider) writes a verbal reflection.
  Provider failure → deterministic template, honestly labelled
  `[heuristic reflection]`.
- The newest ≤3 reflections (char-capped,
  `MAX_REFLECTION_CHARS`) are injected into the system prompt of
  subsequent turns (`## Reflections from earlier turns`).
- Cancelled turns do **not** reflect.
- CLI: `primecortex reflect list [--session ID] | show <n>`.
- **Trigger persistence**: the full trigger context (outcome /
  importance sum / window) is stored losslessly as JSON in
  `trigger_json` (`ReflectionTrigger::to_json/from_json`);
  legacy rows without JSON fall back to the label parse
  (`from_label`). Evidence ids cite memory entries / message refs.
- Honest split: prompting is model-assisted (free text from the
  Reviewer); triggering (outcome signal, caps) is deterministic.

### Costly successes (pc12)

Beyond failures, a *verified* success that was expensive to reach
also distils end-of-episode through the same Reflector path —
learning from costly successes, not only from failures
(`crates/primecortex-core/src/reflect.rs`:
`TurnSignal::verified_success`, `costly_success_reasons`,
`ReflectionTrigger::CostlySuccess`; wired in
`agent.rs::run_learning_after_turn`).

**Fires when** the turn is a verified success — clean finish, not
cancelled/steps-exhausted/loop-guard-aborted/quiet, no explicit
failure signal, and positive substance evidence (≥1 executed tool
or an explicit success signal; never a model self-assessment) —
**and** at least one costly signal held during the turn:

- **(a) Steps over the task-class p50.** With ≥3 usable historical
  samples the threshold is the (upper) median of final assistant-
  message counts per persisted session under the same task slug
  (newest 50 sessions scanned, current session excluded); the
  turn fires only strictly *above* that median. Without usable
  history an absolute floor applies: steps ≥ 15
  (`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`).
- **(b) ≥1 recovered tool error**: a denied/blocked/malformed/
  failed tool call occurred mid-turn and the episode still
  finished cleanly. (Loop-guard nudges are (d), not (b).)
- **(c) User correction at turn start** (`is_user_correction`) on
  a verified success.
- **(d) Loop-guard nudge but clean finish**: a repeated identical
  call was nudged (≥3rd) and the turn later finished cleanly.

**Does NOT fire:** cheap clean successes (few steps, no
errors/correction/nudge — the normal read-edit-verify turn makes
no Reviewer call); unverified clean text-only turns (no executed
tool, no explicit signal — even at 99 steps); quiet stops;
loop-guard *aborts* (a failure end state, reflected as failure);
steps-exhausted turns; and **cancelled turns never fire** (the
learning pass early-returns and `reflection_needed` is false).

**Label honesty:** the persisted trigger is the distinguished
`costly_success` (label column) with the fired reasons in
`trigger_json` (`outcome: "success"`); it is never stored as
`TurnOutcome{outcome:"failure"}`. The learning pass pools costly
successes as **success** (ExpeL pool + playbook counters) — the
legacy `TurnSignal::label()` still reads `neutral` for a
recovered-error turn (tool errors block the plain success label);
the costly trigger is the mark that carries the distinction. A
user correction on a costly success no longer downgrades the
reflection to `failure` (that legacy downgrade survives only for
non-costly success turns). MemRL recall credit is unchanged: a
turn with tool errors still rewards injected memories with 0.

**Restgrenzen (p50 data basis):** final per-turn steps are not
persisted anywhere in the session store (schema intentionally
unchanged for this change), so the p50 derives from existing
store data only (`list` + `load`): per-session assistant-message
counts under the same ExpeL task slug, capped at the newest 50
sessions. A multi-turn session therefore contributes its whole-
transcript round count rather than one episode's steps, which
inflates the median in long-lived sessions and makes (a) harder
to fire there; <3 matching sessions fall back to the absolute
15-step floor. Threshold choices: 15 sits above a cheap
read-edit-verify turn (2–5 rounds) and below the default
25-step budget; the 3-sample minimum keeps 1–2-session "medians"
from firing spuriously; the upper median for even counts is the
conservative direction. No live-model quality evidence: covered
by fake-provider tests only.

## 2. ExpeL experience pool + insights

`crates/primecortex-memory/src/expel.rs`.

- Pool: successful/failed trajectories as memory entries tagged
  `expel:success` / `expel:failure` (+ `expel:<task>`).
- Insights: `kind = insight` entries with an importance count.
  Operators ADD (starts at 2), EDIT, UPVOTE (+1), DOWNVOTE (−1;
  deleted at 0). Persisted in the `insight_count` column.
- Pair extraction compares a success/failure pair for one task;
  with a provider the model drafts the lesson, without one a
  deterministic template names the differing moves. The insight is
  graph-linked (`supports`) to the success entry.
- **Production pooling (wired)**: `Agent::reflect_after_turn`
  calls `pool_add` after every non-cancelled turn that has a
  memory store (success = finished cleanly), with a compact
  deterministic summary (outcome + last assistant text, capped) —
  no provider call on this path, so the fake provider is a safe
  no-op for drafting (the pool row itself is still written
  deterministically). When the task's pool then holds both a
  success and a failure entry, one deterministic insight is
  persisted via `apply_insight_op(Add)`, deduped against the
  store by normalized text. Task slug = first user message
  reduced to alnum tokens (≤40 chars).
- CLI: `memory lessons` (insights first, with `[count=N]`), and
  `memory insight add|edit|upvote|downvote <id>`.

## 3. ACE evolving playbook

`crates/primecortex-memory/src/playbook.rs`.

- Entry: `id, heading, bullet, helpful, harmful, updated_at`
  (counters encoded in the stored text suffix; no schema change).
- Roles stay separate: Generator *uses* it (rendered into the
  system prompt at turn start), Reflector *distills* candidate
  bullets (`distill_lessons`, provider-assisted with template
  fallback), Curator *merges* deterministically as a **delta**
  (`curator_merge` — existing bullets survive untouched; duplicates
  merge counters; contradictions raise harmful).
- Grow-and-refine (`prune_playbook`): duplicates merge,
  `harmful >= 2` pruned, `harmful > helpful` pruned. Triggered when
  count > 40 or rendered size > 8000 chars (`needs_refine`).
- **Production curation (wired)**: when the stored playbook reports
  `needs_refine`, `Agent::reflect_after_turn` runs `curator_cycle`
  post-turn with candidates from the deterministic
  `distill_lessons` fallback (`provider = None` — honestly
  merge/prune only, no extra LLM call). `primecortex playbook
  curate` runs the same cycle manually with candidates proposed
  from recent non-playbook `Lesson` entries in the store, and
  prints the counters (`kept/added/merged/pruned`).
- CLI: `primecortex playbook list|show <id>|prune|curate`.

## 4. Voyager skill composition + top-5 retrieval

`crates/primecortex-skills/src/{format,registry}.rs`.

- Front-matter `composition: a, b` lists base skills; a composed
  (Active) skill injects itself **plus all base skills**
  (recursive, deduplicated, depth ≤ 8). Non-active bases are never
  injected — a composition cannot smuggle a candidate skill past
  the eval gate.
- Retrieval: `top_skills` returns the top-5 (default) scoring
  active skills for the prompt in the session cwd, expanded.
  Without an embedder this is deterministic keyword scoring (same
  as `select_for_project`); `top_skills_hybrid` optionally blends
  cosine similarity (weight 0.5) when the caller supplies vectors.
- The 0.7 eval gate + incumbent win (`promote_if_better`) applies
  to compositions exactly as to base skills.
- **Turn injection (wired)**: at turn start the agent selects the
  top-3 via `top_skills_hybrid(prompt, cwd, 3, None)` (no embedder
  vectors on this path — keyword ranking) and renders progressive
  disclosure (`render_turn_skills`): name + description (≤240
  chars) for all three, full instructions only for a top-1 with
  score ≥ 0.5, whole section hard-capped at 6000 chars. Empty
  selection → no section (bit-stable). The registry comes from
  `attach_learning` (`<data>/skills`) and attaches whenever it is
  non-empty, independent of the learning opt-in (G1):
  `PRIMECORTEX_LEARNING=0` leaves the learning layer off but
  user-installed skills still inject.
- **`skills extract` (wired)**: `primecortex skills extract
  <name> [--text TEXT|--file PATH]` (transcript from stdin
  otherwise; role-tagged lines `[user]/[assistant]/user:/### …`)
  distills exactly ONE candidate via
  `extract_candidate_model_assisted` — with a real reviewer
  provider when one is configured, with the deterministic
  heuristic otherwise (the fake wire maps to the heuristic
  honestly). The candidate is written **inactive**; promotion
  stays eval-gated via `skills promote`. No auto-activation.
- **Promotion evidence (G2)**: `skills promote <name> --run <id>`
  accepts only a recorded **live** run **bound to that skill**:
  the record carries the skill name, the SHA-256 of the exact
  `SKILL.md` bytes evaluated, arm A (no skills) and arm B (only
  this skill) means, the task count and task ids — all covered by
  the record content hash. The producer is
  `primecortex eval bench --skill <name>`: it selects the bench
  tasks the registry's own selection picks for this skill (none →
  nothing recorded, said out loud), runs both arms with the same
  provider and no rig fake scripts, labels the kind from the
  provider slug (`fake`/`echo` → `contract`, else `live` — never
  a flag), and prints n, A and B with "no significance test yet"
  (statistics are T16). Promotion requires B >= threshold (0.7)
  AND B strictly above A, and the recorded hash must still match
  the current `SKILL.md` bytes. Refusals name their reason:
  contract runs, runs without a skill binding, runs bound to
  another skill, and "skill changed since the eval run" — each
  exits non-zero and writes nothing. `--force-unverified` is the
  only bypass; it still writes `unverified: true`. Old records
  without a binding still load (and never promote).

## 5. Generative-agents memory stream

Importance lives on `MemoryEntry` (`importance`, 1–10): rated by
the reflector when available, else heuristic (lesson 8, insight 7,
procedure 6, preference 5, fact 4 — `effective_importance`).

- `reflection_due(entries, window, threshold)`: importance sum
  over the newest `window` entries ≥ threshold (default 100)
  → periodic reflection due, citing `evidence_ids`.
- `Reflector::reflect_on_memories` writes that reflection
  (model-assisted, template fallback).
- CLI: `primecortex memory reflect [--force]` (`--force` reflects
  below threshold; without it, a below-threshold run is a no-op
  with an explanatory message).

## 6. MemGPT paging

`crates/primecortex-core/src/paging.rs` — an explicit layer OVER
the compaction service (no signature breaks):

- History splits into pages (`page-0`, `page-1`, …). A page is
  `InContext` (verbatim) or `Out` (one-line stub; full text kept).
- `memory.page_out(page_id)` / `memory.page_in(page_id)` swap
  explicitly; `page_in` restores **verbatim** (unlike compaction
  summaries). The agent loop only advertises these tools when a
  paging budget is configured.
- `page_out_to_fit(budget)` swaps oldest non-head pages out until
  the in-context estimate fits; token accounting reuses the
  compaction chars/4 estimate, per page.
- Honest limits: paging state is session-local (the session store
  history stays the durable copy); stubs are fixed markers, not
  summaries — summaries remain the Compactor's job.

## What is heuristic vs model-assisted (summary)

| Piece | Deterministic | Model-assisted |
| --- | --- | --- |
| Reflection trigger (outcome, importance sum, caps) | yes | — |
| Reflection text | template fallback | Reviewer drafts (fake in tests) |
| Insight extraction | template fallback | provider compares pair |
| Playbook distill | template fallback (production post-turn path) | provider drafts bullets |
| Playbook merge/prune | yes (delta, counters) | — |
| Skill retrieval | keyword default; cosine only with vectors | embedder optional |
| Skill injection (turn start) | yes (top-3, progressive disclosure, 6000-char cap; keyword ranking, no vectors wired) | — |
| ExpeL pooling (post-turn) | yes (deterministic summary; pair insight via template) | provider pair-draft only via library API, not the turn path |
| Skill extraction (`skills extract`) | heuristic fallback (fake wire) | real reviewer provider when configured |
| Paging | yes (explicit, reversible) | — |

## 7. User/profile facts (auto-extraction)

`crates/primecortex-core/src/profile.rs`, wired in
`Agent::reflect_after_turn` (after reflection, best-effort) and in
`attach_learning` (`cfg.profile_store`, same memory-store open as
the playbook; opt-out `PRIMECORTEX_LEARNING=0` leaves it unset).

- **Nudge (Hermes-style):** extraction runs only every Nth
  completed turn (`profile_nudge_interval`, default 10, `0` = every
  turn; clamped ≤1000) — **failure turns always extract
  immediately**. An empty result ("nothing new") is valid output;
  the prompt says so explicitly (`If nothing is worth saving,
  return an empty JSON array`) and nothing is forced/faked.
- After a due turn, the Reviewer provider (the SAME
  `reflector_provider`, never a second provider) is asked once to
  extract **only explicitly stated, durable** facts about the
  user/project/infrastructure from the transcript tail (~8000 chars:
  preferences, standing rules, hosts, stacks) as
  `[{"kind":"fact|preference","text":"...","importance":1-10}]`.
  The top-10 related existing facts (FTS recall over transcript
  keywords, Mem0-style) are passed as dedup context.
- Importance: critical rules/prohibitions 9–10, stable preferences
  6–8, fleeting facts 1–4 (clamped at parse; missing → 5).
- Persisted **ADD-only** as `Fact`/`Preference` entries with
  `importance=Some`, tag `profile` plus heuristic `entity:<name>`
  tags (capitalized phrases/quoted terms, no LLM call), confidence
  0.7, deduplicated against the store (normalized text + kind;
  repeats are skipped, no confidence boost). Existing entries are
  never overwritten or deleted. Caps: ≤8 facts/extraction, ≤500
  chars/fact, broken entries skipped individually, unknown kinds
  discarded, code-fenced JSON tolerated.
- **Contradiction (ADD-only):** a new fact sharing an `entity:` tag
  whose text contradicts an old entry (`texts_contradict`) keeps the
  old row, tags it `superseded`, halves its confidence, and links
  `supersedes` → old. The old row is never deleted.
- **Links (A-MEM-light):** ≤2 `supports` graph edges per new fact
  to existing entries sharing an entity tag (ranked by token
  overlap). No evolution/rewriting of old texts.
- **Prompt rendering (Letta-light):** stored `preference` entries
  (≤10 newest, 2000-char cap) render into every turn's system
  prompt (`## User profile preferences`); facts surface via normal
  recall only.
- **What is NOT extracted:** secrets, passwords, keys (prompt
  forbids them); guesses or inferred traits (prompt requires
  explicit statements only); transient small talk. Without a
  Reviewer provider there is no model call at all; with the fake
  provider the non-JSON reply parses to nothing — nothing is
  persisted and nothing is fabricated. Cancelled turns extract
  nothing (same rule as reflections). Errors never fail the turn.
- **Honest limits:** extraction quality depends entirely on the
  live model's adherence to the prompt — tested only against fake
  providers (scripted replies); live quality is unmeasured. Dedup
  is exact/normalized-text only, not semantic: a rephrased repeat
  can still duplicate (the FTS dedup context only *asks* the model
  to avoid repeats). No bi-temporal `valid_at`/`invalid_at` (Zep):
  `superseded` is a tag + `supersedes` edge + confidence decay, not
  a validity interval — only `created_at`/`last_used_at` exist. No
  sleep-time/background agent: extraction runs synchronously
  best-effort after the turn (turn latency grows when due — one
  extra Reviewer call), never as a daemon. No Letta-style memory
  blocks with hard char-limit enforcement by the store: the
  preference block is a capped render at prompt time, facts have
  no block home at all.

## 8. Per-turn injection log + hard learned-context budget (Opus Punkt 4)

`crates/primecortex-core/src/session_store.rs` (`turn_injections`) +
the turn-start planning in `crates/primecortex-core/src/agent.rs`.
This is the measurement prerequisite for credit assignment
(Epic E): before any "learning works" claim, we can now see exactly
which learned items reached which provider call.

- **What is logged:** at every main provider call of a turn, one row
  per learned-context candidate of the dynamic user suffix —
  `kind` (`preference`/`skill`/`recall`/`harness_notes`/`playbook`/
  `reflection`), `item_id` (memory/playbook entry id, skill name;
  reflections and id-less playbook bullets get a synthetic
  content-hash id because they carry no store id), `chars`
  (estimated rendered-line length in Unicode scalars, shared
  section headers excluded), `provenance`, and `included`. Rows are
  written in ONE transaction immediately **before** dispatch
  (crash-safe, like the tool-effect ledger), read back via
  `SessionStore::turn_injections(session_id)`. The suffix is
  byte-stable within a turn, so multi-step turns repeat the same
  rows per step (differing only in `step`) — aggregation by
  turn/item is the reader's job. Post-turn Reviewer calls
  (reflection/profile extraction) do not carry the suffix and are
  not logged. Logging is best-effort: without an attached session
  store (`AgentConfig::reflections`) there is nowhere durable to
  write and the log is skipped; a write failure warns but never
  fails the turn. No candidates → no rows.
- **Hard budget:** total learned content per turn ≤ 6_000 chars
  (`MAX_LEARNED_CONTEXT_CHARS`, replacing the old 8_000 tail-truncate)
  ≈ 1_500 tokens at the honest `chars/4` estimate
  (`estimate_learned_context_tokens`) — an estimate, not a
  tokenizer; the char cap is the enforced bound. Allocation is
  greedy and atomic in priority order **preferences > skills >
  recall > harness notes/playbook > reflections**: an item that
  does not fit the remaining budget is dropped whole (never
  half-rendered) and logged with `included = false` — no silent
  truncation, no unbounded growth. A final fit loop additionally
  guarantees the assembled total *including section headers* never
  exceeds the cap. Section renderer caps binding below the global
  budget (prefs 2_000, reflections 4_000, playbook 8_000) pre-filter
  candidates by simulating their renderer, so the log only ever
  lists items a renderer would actually emit. MemRL recall rewards
  and playbook attribution now follow the same final include flags:
  dropped items earn no outcome credit.
- **Provenance (basis only, no gate yet):** every row carries
  `provenance` — `store` for items retrieved from a persisted store
  (memory entries, playbook, skills, reflections; coarse because
  the stores do not yet record per-item generation origin),
  `heuristic` for harness notes (operator text, neither stored nor
  model-generated), `model` reserved/unassigned. Epic E's credit
  assignment and poisoning gate will read exactly this column plus
  `included`; nothing enforces provenance today.
- **Honest limits:** per-item `chars` are estimates of the rendered
  line (the skills full-text share mirrors the renderer's caps but
  can differ by trimming); token figures are `chars/4`, off by a
  third or more on real text. The log records the *plan* at
  dispatch time — a provider that errors mid-stream still leaves
  rows (the call was dispatched), and a cancel winning the race
  right after the write can leave rows for a call that never
  dispatched. `fork` does not copy rows; `delete` removes them.

## 9. Stall detection — shadow mode + false-abort accounting (Opus Runde 3, Punkt 3)

Progress-based stall detection (nudge after
`STALL_NO_PROGRESS_STEPS` no-progress steps or
`STALL_IDENTICAL_ERRORS` identical errors, honest abort on a
second trigger) has two modes, selected by
`PRIMECORTEX_STALL_MODE=active|shadow` (read at `Agent::new`;
`Agent::with_stall_shadow` is the host/test seam):

## 10. Production holdout — repeat-mistake measurement (Opus Runde 6, Q4)

Bench arms (off/frozen/oracle/trace) ran out of task supply, so
the net effect of the production lesson layer is measured in real
use instead. The instrument has four parts:

- **Mode `Holdout`** — a fourth `LessonStoreMode` value (beside
  `Off`/`ReadOnly`/`ReadWrite`). Retrieval runs exactly as under
  `ReadWrite`, but nothing renders: each would-be injection is
  logged in `turn_injections` as `included = false` with
  provenance `store:shadow` (budget drops keep `store:budget`,
  stale/probation rows keep their labels — both arms log
  comparable rows). No `included = true` lesson row can occur,
  and the lesson text never reaches a prompt. Writes/distillation
  continue in BOTH arms (the store must not be arm-biased);
  attribution never moves under holdout because nothing renders.
- **Assignment** — in the CLI session factory (`build_agent`,
  TUI agent factory) via
  `primecortex_core::apply_holdout_assignment`:
  `sha256("{salt}\x1f{cwd}\x1f{session_id}")[..8] mod 100 < pct`
  → `holdout`, else `on`. Blocked by project (cwd in the
  preimage). Defaults: pct = 50 (`PRIMECORTEX_HOLDOUT_PCT`,
  digits 0–100), salt = `primecortex-holdout-v1`
  (`PRIMECORTEX_HOLDOUT_SALT`). The drawn arm persists in the
  additive `sessions.holdout_arm` column so later knob changes
  never re-draw a running experiment. Env tunes the split only —
  an explicit `PRIMECORTEX_LESSON_STORE=off|readonly|holdout`
  always wins over the draw, and a pure process-env arm switch
  is deliberately NOT offered (it clusters sessions by process
  and leaks the arm across them).
- **Mistake signature** — `(class, tool_name, error_fingerprint,
  family_tag)`: class is the pc15-eval taxonomy class where a
  caller can derive one, else the pc12 error class (stored
  transcripts carry no taxonomy, so production uses pc12 — see
  `MistakeSignature` docs); fingerprint is normalized with the
  pc12 rule (`normalize_error_string`:
  paths → `<path>`, digit runs → `<n>`); `family_tag` is the
  lesson scope when derived from a lesson, else unknown
  (`None` = wildcard on match). Builders:
  `lesson_mistake_signature` / `build_lesson_signature_map`.
- **Report** — `SessionStore::holdout_session_inputs(map)` joins
  arm + eligible rows (`store` included / `store:shadow`) +
  later-turn error results; `holdout_report(inputs)` returns
  per-arm counts and rates. An *eligible* session is one whose
  injected/shadow lesson signature occurred again in a LATER
  turn — the primary metric is the per-arm repeat rate over
  eligible sessions; secondaries: new-signature rate (harm
  signal) and `fraction_zero_eligible`. Missing occurrence data
  yields honest `None` rates, never a fabricated 0.

Honest limits: same-turn repeats are not observable from stored
transcripts (no step index — an on-failure trigger and its own
repeat in the same turn do not count); scope lessons without a
derivable error fingerprint never enter the eligible set; the
lesson-signature map is built from what this session's
transcript can still resolve.

Pre-registered split and decision rules (Opus Q4, also in the
`primecortex_core::agent` module docs): the default split is now
0% (holdout is opt-in via `PRIMECORTEX_HOLDOUT_PCT`, T9); when an
operator enables a split, read it with `primecortex learning report`. At n = 200, if the repeat-rate
CI includes zero: point estimate ≤ 0 (or new-signature rate up
by more than 2 points) → learning layer off by default (writes
and shadow retrieval keep running; stop building on it);
favourable point estimate → continue to the n needed for 80%
power, and add no features to the layer meanwhile; eligible
fraction < 15% → the problem is coverage/retrieval relevance,
not lesson quality — fix retrieval first.

### Runde 7 hardening — power check + sequential rule (Punkte 2+3)

R7 Q2: **the n = 200 read is probably underpowered — size it
before reading it.** Every `holdout_report` now also carries a
`HoldoutPowerCheck` (`report.power_check`, additive — counts and
rates above are unchanged):

- `eligible_fraction` / `zero_eligible_fraction` — estimated
  from the assigned sessions seen so far (the R7 instruction:
  compute the power check from the first 50 sessions'
  zero-eligible fraction).
- `repeat_rate_reduction` (+ Wald 95% CI,
  `repeat_rate_reduction_ci95`) and `new_signature_increase`
  (treatment − holdout).
- `required_sessions_per_arm` — normal approximation, two-sided
  α = 0.05, power 0.80:
  `n_elig = (z_{1−α/2}·√(2p̄(1−p̄)) + z_power·√(p_t(1−p_t)+p_c(1−p_c)))²/(p_c−p_t)²`,
  then `ceil(n_elig / eligible_fraction)` (R7 worked example:
  30% → 15% repeat rate needs ≈ 120 eligible per arm; at ~30%
  eligible, n = 200 gives only ~30 eligible per arm —
  underpowered). Rates are smoothed `(k+0.5)/(n+1)` inside the
  formula so a degenerate 0/1 arm cannot collapse the n; the
  reported rates stay unsmoothed.
- `verdict`: `powered` | `underpowered` | `inconclusive` |
  `coverage_problem` (eligible fraction < 15% at ≥ 50 assigned).
  Empty input and a zero observed reduction are honestly
  `inconclusive` — no finite n powers a null effect.

R7 Q2/Q4 sequential rule — `holdout_decision(report)` (pure,
read-only; also cached as `report.decision_hint`), evaluated
in this order, first match wins:

1. **Harm:** new-signature increase > 2pp → `Kill`
   (injection off by default — `HoldoutDecision::Kill`, alias
   `DISABLED_RECOMMENDED`; writes and shadow logging stay on).
2. **Coverage:** power verdict `coverage_problem` →
   `CoverageProblem` (fix retrieval/coverage first).
3. **First look (n ≥ 200):** 95% CI on the reduction spans
   BOTH −5pp and +5pp → `ExtendTo400` — once only; at n ≥ 400
   the extension is exhausted and the rule stops extending
   regardless.
4. **Final (n ≥ 200 and powered, or n ≥ 400):** point estimate
   ≤ 0 → `Kill`; > 0 → `Keep`.
5. Otherwise `Continue` (including an empty report:
   `Continue` + `inconclusive` verdict).

Defaults while the holdout runs (R7 Q3, now stated in code —
`agent` module docs + `INJECTION_BUDGET_TOKENS_PER_SESSION`):
injection on **only** in the treatment arm (no override turns
it on in holdout sessions; an explicit
`PRIMECORTEX_LESSON_STORE=off|readonly|holdout` always wins
over the draw); lesson writes/mining **on in both arms**;
shadow retrieval logging **always on** in both arms; injection
budget **hard cap ≈ 1.5k tokens per session** — enforced bound
6000 chars per turn (`MAX_LEARNED_CONTEXT_CHARS`, planner
`plan_injection_budget`), token figure 1500 estimated. New
installs: inject off by default until the holdout reads
positive.

Honest limits of the R7 additions: the power check sizes the
effect *at the observed rates* (point estimates from the same
early data); its eligible denominators are the report's
eligible-session counts (exact when occurrence data is
complete — incomplete data already poisons the rate, and with
it the check, to `None`); the Wald CI is a normal approximation
(smaller n are read via the `inconclusive`/`underpowered`
verdicts, never via the point estimate alone); the 1500-token
cap is a per-turn rendered-context cap re-applied each turn,
not a lifetime session ledger.

- **Active** (code default — normal operation unchanged): the
  nudge/abort behaviour above.
- **Shadow**: a trigger neither nudges nor aborts. Instead the
  would-be trigger is reported as a fact —
  `TurnObserver::on_stall_shadow(reason, would_abort)` per trigger
  step, plus the additive `TurnOutcome.stall_would_nudge` /
  `stall_would_abort` fields — and the turn runs on. A
  `would_abort` on a turn that finishes verified-successfully is a
  measured false abort; proof runs must use shadow (and assert the
  parsed mode in their config hash) until shadow data is green.
  No store table is involved — the facts ride the observer/outcome.

Signature and exemption refinements that shipped with shadow:
read observations are range-inclusive (an
`offset`/`range`/line-range argument distinguishes slices, so
chunked reads are progress even when the returned bytes coincide;
the built-in `fs.read` currently exposes no range arguments, so
this binds for range-carrying read tools), steps whose executed
tool ran ≥60s (harness-measured dispatch latency — polling) never
count as no-progress (the stall window freezes), and pure
reasoning/text-only steps are never judged. Documented limits:
non-deterministic results always look new, range keys nested
under non-standard argument names are not seen, and the
long-tool exemption is per executed call latency within the step.


---

## Wave 4 learning v2 — verified, scoped, dose-limited lessons

Wave 4 (T16 + orchestrator items 10–11) closes the gaps the R3B
research (parts 3–6) identified against conditions C1–C8. Mapping
condition → mechanism → file:

| Condition | Mechanism | Where |
|---|---|---|
| C1 external verified outcome | `TurnSignal::verified_success` now requires real verification evidence (`VerificationEvidence`): an explicit checker outcome, or an allowlisted test/build/check command (`cargo test|check|clippy|build`, `pytest`, `npm/pnpm/yarn/bun test`, `go test`, `make test|check`) exiting 0 after the turn's last mutation. Running tools alone is no longer success evidence. | `reflect.rs` (`derive_verification_evidence`, `is_verification_call`), wired at all five `TurnSignal` sites in `agent/turn.rs` via `turn_verification` |
| C2 recurring task family | Task bank expanded to 10 families × ≥5 instances (55 total; the five Wave 4 families carry 6 each): missing-registration, wrong-layer, generated-header, error-code-registry, timeout-config-key. Hidden variants unchanged (`hidden_variant()`), screening stays the CLI `--screen` path. | `primecortex-eval/src/taskbank.rs` |
| C3 lesson carries unseen information | Store-side specificity write gate: non-`force` lessons failing `check_lesson_specificity` are refused with the verdict reason named; template boilerplate can no longer enter the store as injectable content. | `primecortex-memory/src/lessons.rs` (`upsert_lesson`) |
| C4 mechanism-level text | Episode-grounded pair distillation: one Reviewer call per success/failure pair, accepted only when ≥1 grounded token from the rule appears in an episode digest. Template paths (ACE `provider = None`, ExpeL template insight) no longer create injectables — the ACE path maintains counters/pruning only (stated in `outcome.rs`). | `primecortex-core/src/agent/lessons/distill.rs`, `agent/outcome.rs`, `agent/learning.rs`, `primecortex-memory/src/expel.rs` |
| C5 scoped, precise retrieval (≤1–2 items) | Dose limits: 1 lesson per injection event (`LESSON_INJECTION_TOP_K` 3→1); a second renders only in on-failure events whose first lesson matched the exact error-signature tier. Dedicated 1,200-char per-turn lesson budget counted separately from the shared 6,000-char pool, so profile preferences cannot starve lessons. Reflections follow the same rules (dose 1, window 20, eligible triggers only, same budget). | `agent/lessons/inject.rs`, `agent/after_turn.rs`, `agent/turn_setup.rs`, `reflect.rs` |
| C6 held-out selection gate | Quarantine on the first verified harmful attribution (retrieval exclusion, force exempt, snapshot-hashed); probation graduation tightened to ≥20 injections with `helpful > harmful` and `helpful ≥ 1`; `shadow_eligible` counts would-be injections. RSEA-style held-out promotion remains the pilot's frozen-store gate, now enforced by batch-validity gates (placebo inclusion ≥ 80%, leading indicator ≥ 30%, token coverage 100%; live batches failing a gate print `BATCH INVALID` and exit 2). | `primecortex-memory/src/lessons.rs`, `primecortex-eval/src/suite.rs`, CLI `eval_pilot` |
| C7 acted-on instrumentation | Trace facts carry `target_path` for fs-family dispatches (redacted like `command`); pilot records persist per-lesson injection facts (`PilotInjectionFact`) so inclusion → behavior is auditable after per-cell stores are deleted. | `agent/observer.rs`, `agent/approval.rs`, `primecortex-eval/src/trace.rs`, `suite.rs` |
| C8 headroom (off-baseline mid-range) | The `--screen` keep rule (off ≤2/3 AND oracle 2/2) now screens against a 10-family bank whose conventions are not inferable from the seed surface; screening itself is unchanged and no live screening ran in this task. | `primecortex-eval/src/suite.rs` (`screen_tasks`), `taskbank.rs` |

Paired statistics gained the McNemar exact p-value and a
task-clustered SplitMix64 bootstrap CI alongside the existing
percentile CI (`suite.rs`, seeded, no `rand` dependency).

**No live effect is claimed.** Everything above is verified by
fake/scripted-provider tests only (the write-gate, quarantine, and
verification-evidence tests were additionally proven red against
the pre-change code). Whether the tightened pipeline measurably
improves task outcomes is exactly what the powered proof run
(240 pairs, within the 50 USD budget) must decide — that run is
T18's guarded procedure, executed by the orchestrator, not by
this change.

## 11. Discovered procedures + structure fingerprints (T32)

The verified-evidence chain (C1) still gates *verified* lessons,
but browser-navigation and CLI-discovery turns carry no
verification evidence, so they taught nothing: no reflection, no
lesson, no p50 — the chain could not start. T32 adds a second,
independent write path for exactly those turns
(`agent/lessons/discovered.rs`, run from
`run_learning_after_turn` whenever lessons may be written).

**Trigger — "discovered procedure".** In a turn that finished
cleanly (no cancel/steps-exhausted/loop-guard/quiet stop),
mechanical detection over the turn slice finds at most one
lesson per pattern:

- **(a) failed → changed retry:** a call failed (error result,
  non-zero exit envelope, or usage/required-flag output) and
  the same tool/program then succeeded with different
  arguments;
- **(b) verification fail → pass:** an allowlisted verification
  call (`reflect::is_verification_call`) failed and the same
  check identity later passed;
- **(c) long exploration, short path:** ≥6 resulted tool calls
  before a non-empty final answer; the lesson names the
  navigation structure that produced the answer (§12), never
  the answer and never tool names.

Distillation is one reflector call (≤400 tokens) when a real
provider is configured (never a `fake`-slug provider — the
deterministic template serves instead, and is the fallback on
any provider/parse failure). Form is "When <trigger>, <action>".
Every draft passes `discovered_guard` before the store sees it:

- **secrets refuse the lesson** (credential markers or a long
  mixed alphanumeric token);
- absolute paths reduce to the file name and the turn cwd is
  stripped; URLs collapse to their path pattern (host/port
  dropped, id segments → `{n}`); bare `host:port` loses the port;
- **task answer values are stripped** — numbers/prices, quoted
  strings, code-like tokens and mid-sentence capitalized names
  from the final answer become `<value>`;
- then the store's specificity gate applies as usual.

Success shapes are built from structure only (program basename,
long flags, a bare alphabetic subcommand word; argument *keys*
for non-shell tools) — interpreter code such as
`python3 -c "…"` never enters a lesson (regression-pinned).
For pattern (a) the shape is the *changed* structure: the
succeeding program plus the flags it added or changed, keeping
enumerated alphabetic values (`--format=json`, `--mode=strict`;
numeric values dropped), so the lesson carries the discovered
procedure itself. Pattern (b)'s template (and shape) name the
full passing command, script-style checks included
(`./ci/test.sh --fast` counts via a test/check-segment rule on
the program basename, beyond the reflect allowlist).

**Scope — structure fingerprint, not cwd/origin**
(`primecortex-memory::fingerprint`). Computed at turn start,
before tools can pollute the listing, and carried through the
turn (`TurnStructure`):

- workspace: `fpws:<h16>` — SHA-256 (16 hex) over the sorted
  top-level entry names plus sorted top-level executable-file
  names; the cwd itself is excluded;
- subject: `subj:<rel>` (optionally `|<fpws:…>` precision-tagged)
  — the relative program/script path the triggering calls ran
  (`tool`, `ci/test.sh`). Whole-workspace fingerprints differ on
  every instance of families whose data files rotate, so
  workspace lessons are keyed by *subject*: served when that
  subject exists (executable, top level or one directory deep)
  in the new workspace; the embedded fingerprint is a precision
  signal (exact-structure matches rank first);
- web: `fpweb:<h16(path)>:<h16(title)>` — path pattern (scheme,
  host, port excluded; digit/long-hex segments → `{n}`) and
  sorted title tokens. Web lessons are **not** probed at turn
  start (path-only matching would serve one site's lesson to
  every site starting at `/index.html`); they serve at
  observation time instead (below), where title and path are
  both known.

Retrieval (`lessons_for_fingerprint`, queried at turn start
alongside prompt paths) serves a lesson from instance 1 in
instance 2's different temp dir / different port when the
structure or subject matches, and never on a mismatch
(LEARN-2 staleness stays meaningful: mismatch = not served).
Fingerprint-scoped lessons are exempt from the probation
coin-flip — the exact-structure match is their relevance gate,
and fresh sessions would otherwise withhold half at random;
attribution and quarantine still apply after injection.
Provenance is `sub_trajectory` (the in-turn fail→success segment
is the evidence; `verified_outcome` stays `false`).

**Web lessons at observation time.** After the first successful
`browser.open`/`browser.run` result of a turn
(`finish_tool_result` in `agent/approval.rs`), the page title
and path are known mechanically from the result. Matching
lessons (full `fpweb:` scope: path pattern **and** title
tokens) append to that tool result as a bounded, labelled block
(`## Lessons for this page (from prior sessions)`, ≤400 chars,
inside the turn's lesson budget), once per turn per page
structure, recorded in `lesson_state.rendered` with
`sent_at_call` at append time so attribution sees them exactly
like turn-start lessons.

**Agentic path.** `memory.add` with `kind=lesson` now also
writes the injectable lesson record into the same store the
turn attached (agent-reported provenance, guarded, optional
`trigger`/`scope_glob`, fingerprint scope by default); on the
bench runner the core memory tools are registered on the
data-dir store when a learning data dir is attached. `memory.add`
is already eager under Smart (`SMART_EAGER_TOOLS`), so it needs
no `tool_search` detour there; Rich offers it upfront. The
default system prompt carries one generic line advising saving
a discovered non-obvious flag/navigation procedure this way.

**Quarantine after untrusted content (LEARN-9).** A `memory.add`
with kind `preference` or `lesson` (or the `playbook` tag) in a
turn that has ingested untrusted content (web/browser/MCP
results or reads outside the workspace — the `TurnProvenance`
signal the lethal-trifecta gate uses) is dispatcher-marked and
stored **quarantined**: the entry carries a `quarantined` tag,
preferences are suppressed from injection, playbook loading
filters it, and lessons get no injectable record yet. A planted
standing instruction therefore never reaches a later turn.
Release is human-owned: the approval-gated `memory.confirm`
tool (granted through the CLI/web approval path) strips the
flag and writes the lesson record with its original trigger.
`memory.forget` likewise requires approval — deleting durable
entries is never the model's unilateral call. Code Mode inner
calls cannot be re-marked, so the call gate forces inline
approval for the same shapes instead.

**Anti-junk.** The store dedupes new rows by normalized
text + scope (returning the existing id) and caps lessons per
scope at 50 (`MAX_LESSONS_PER_SCOPE`, inserts refused beyond
it; replaces by id unaffected). Attribution is the existing
three-valued rule: injected + followed + verified-failed loses
weight and quarantines (agent-reported lessons included);
unverified turns stay neutral.

**Honest counter.** `harness_bench::learning` now opens the
stores by the writer's path rule (`memory.db.cdb` /
`sessions.db.cdb` on disk), counts lessons in **all scopes**
plus reflections and playbook entries, and stamps
`lessons+<n>; reflections+<n>; playbook+<n>` deltas per row.
Earlier `lessons+0` rows were this bug (see
`docs/benchmarks/HISTORY.md` counting correction); the pre-T32
learning-track deltas were noise.

**Proof (offline).** `crates/primecortex-eval/tests/harness_bench_learning.rs`:
a scripted `python3` fail→changed-retry turn writes exactly one
lesson; instance 2's first request (different temp workspace,
same seed structure, shared data dir) contains it in the
`## Lessons (scoped)` block; a fresh-arm instance 2 does not.
Live-model transfer (steps on instances 2..N) is *not* proven
here — that remains the orchestrator's live acceptance run.

## 12. Lesson quality (T35)

T32's live acceptance stores showed three junk shapes reaching
the table — a tool-name chain as pattern-(c) text, a retry whose
only change was an internal `session` key as pattern-(a) text,
and a raw tool-result echo (`fs.edit … → ok: {…}`) stored by the
sub-trajectory miner — while the best lesson in the store (the
model's own `memory.add` report) was never injected. T35 fixes
the writers, the serving order, and inspection:

**Pattern (c) learns the path, or nothing.** The tool-name-chain
template is gone. A compressed-path lesson must name navigation
structure: for browser turns, the link texts that led page to
page plus the answer page's path pattern (e.g. `Shop Index →
'Archive' → '2024 prices' (path /archive/{n}.html)`; link texts
come from digest `links`, HTML anchors, `follow_link` labels, or
the clicked link, and purely numeric link texts render `<n>`);
for workspace turns, the files and command shapes of the final
successful calls. No extractable structure → no lesson.

**Pattern (a) specificity.** A retry teaches only when the
*interface* changed: an added/changed flag (enumerated values
kept), a subcommand, or a non-plumbing argument key. Changes to
internal parameters (`session`, `timeout_ms`, ids and `*_id`
keys, retry/attempt counters) or a path merely made absolute/
relative are plumbing and yield no lesson.

**One shared validator.** Every non-force production writer —
discovered, sub-trajectory, pair-distilled, costly-success and
agent-reported (`memory.add`) — passes
`primecortex_memory::lessons_quality::validate_lesson_text` at
`upsert_lesson` (checked after the discovered guard and in the
distillation grounding gate as well). The same validator runs
at read time: the serving collectors (turn-start/first-touch,
on-failure, observation-time web) skip stored lessons that fail
it — including pre-gate and `force` rows — log each skip as
`store:invalid_skipped`, and never render them. Rules: 20..=600 chars; no
`→ ok:`/`→ error:` result echoes; no JSON object literals; no
tool-name chains (`a.b -> c.d`); no `(keys: …)` list made only
of plumbing keys; at least three alphabetic words. Sub-trajectory
lessons now read as guidance naming the changing calls ("When
this check fails, fix it via `fs.edit app/textutil.py` and
re-run…") instead of the raw excerpt line. `force` seeding
(placebo/oracle arms) stays exempt, as with specificity.

**Ranking and serving.** Retrieval sorts by tier first:
agent-reported lessons and positively attributed lessons
(`helpful > harmful`, `helpful >= 1`) rank above auto-templated
ones, then attribution score, recency, injections, id (the web
fingerprint precision tier still precedes the provenance tier
for structure probes). Serve up to 3 lessons per turn within the
unchanged budgets (400 chars per block, 1,200 chars dedicated
per turn). The probation coin-flip never starves an
agent-reported lesson, and structure-scoped lessons keep their
T32 exemption.

**Attribution demotes junk.** A rendered lesson that was not
followed in a turn whose steps exceeded the task-class p50
records an unhelpful injection; after K=2 such turns (with zero
helpful) it is excluded from retrieval (`unhelpful_injections`
counter, `force` exempt).

**Truthful inspection.** `primecortex memory lessons` lists the
lessons table across all scopes — id, scope, trigger,
provenance (`agent`/`verified`/`auto`), injections,
helpful/harmful, probation, text — with `--scope GLOB`,
`--json`, `--limit N` (and `--force` retention prune);
validator-failing rows are marked `invalid=true` and
`--prune-invalid` deletes them (count printed, removed rows
reported under `--json`);
insights and kind=lesson entries list in their own sections.
The CLI store opener prefers the CLI layout
(`primecortex.memory.db`) and falls back to the bench layout
(`memory.db`/`sessions.db`) when only that exists, so bench
stores inspect instead of spawning an empty store beside them.
`learning report` takes its injection **total** from the
lessons-table counters the injector writes (the included/shadow
split still comes from the per-call session log).

## 13. Lesson transfer and hygiene, round 3 (T37)

T35's live stores showed the remaining transfer and hygiene
defects: agent-reported lessons scoped to one instance's exact
workspace fingerprint never served in the next instance,
path lessons carrying garbled command fragments merged across
compound shell commands, a lesson about retrying `memory.add`
itself, and path lessons pointing at `answer.txt` — the file
the agent itself writes.

**Subject transfer for agent lessons.** When a `memory.add`
lesson (no explicit `scope_glob`) names a workspace-relative
executable or file that exists in the current workspace
(`./tool`, `ci/test.sh`, a bare subject name like "workspace
tool", a `Makefile`), derivation
(`subject_named_in_text`, `primecortex-memory`) stores it under
`subj:<rel>|fpws:<writer fingerprint>` — the subject is the
serving key (served wherever that subject exists: turn-start
probes now include executable subjects plus top-level files),
the embedded fingerprint the precision secondary. Serving
order is unchanged and bounded: an exact-fingerprint match
ranks above a subject match (probe order is fingerprint first,
then subjects), and the T35 attribution demotion covers
subject-served lessons too, so a wrong transfer dies after
K=2 unhelpful injections. Without a named subject the exact
fingerprint scope stands as before.

**Command hygiene in path lessons.** A pattern-(c) workspace
lesson lists only (a) input files read before any write of the
same path and (b) complete commands taken from successful
`shell.run` calls. Compound commands are split on `;`, `|`,
`&&` outside quotes and each segment is validated and shaped
on its own — flags never merge across segments (`cat
--format=json` wearing the tool's flag is gone), and segments
that are `;`/`---` fragments or lone flags drop. If no
informative item remains, nothing is written. The template
re-filters its items through the same check. The garbled-item
validator rule is scoped to workspace path lessons: a
backticked code snippet carrying `;` in a convention lesson
(a Rust `pub mod <name>;` line) is code, not a fragment —
patterns (a)/(b) instead refuse garbled program tokens at
generation time.

**No meta-tool lessons.** Patterns (a) and (c) never produce a
lesson whose subject is a bookkeeping tool. The catalogue
lives in one place (`META_TOOL_PREFIXES` in
`primecortex-memory::lesson_hygiene`: `memory.*`, `skill.*`,
`todo.*`, `reflect.*`/`reflection.*`, `playbook.*`, `lesson.*`,
`checkpoint.*`) and the shared validator rejects any text
naming one — a retry of `memory.add` is not a workspace
procedure.

**No output-only path lessons.** Files the agent created or
overwrote in the same turn (write/edit/delete-family tools,
shell redirection targets) do not count as navigation; a file
read back after being written does not resurrect it. A path
lesson needs at least one input it read or a command it ran
successfully. The validator's text-only approximation refuses
workspace path lessons naming an output-stem file (`answer`,
`output`, `result` + a data extension).

**Prune.** `memory lessons --prune-invalid` removes all of
the above shapes from pre-T37 stores through the same
validator (new reasons: `meta_tool_lesson`,
`garbled_command_item`, `output_only_path`); the serving
collectors likewise skip such rows instead of rendering them.

**Web navigation inputs (T42).** Browser page visits and link
follows are navigation inputs for the browser chain, unlike a
file the turn itself wrote: a visit opened by URL names its
link from the hrefs collected on earlier pages, a follow names
it from the click, and a multi-action `browser.run` contributes
one step per hop. Link extraction walks `links`/`refs` arrays
at any nesting depth (`digest.links`,
`extraction.digest.links`) and parses structured digest text
(markdown links, `[button: ..]`, heading/list/quote/table
markers stripped) so T38-shaped results teach again; unnamed
repeated visits still teach nothing.

## 14. Structured lessons, generalisation, contrast gating, rejected ledger (T44)

T44 changes the *write* side of every lesson writer. The
T35/T37/T42 refusals stay green; the new rules close the
remaining shapes found in the 5ad468d learning stores.

**Lesson anatomy.** `Lesson` gains an additive
`structure` field (`primecortex_memory::lesson_structure`):
`situation` (when it applies, generalised), `action` (what to
do), `why` (one-line evidence summary), `evidence`
(`{session_id, turn, first_step, last_step}` — indices into the
turn's resulted-call sequence), and `contrast` (the evidence
kinds below). `text` remains the canonical stored form and
equals the compact rendering `When <situation>: <action>
(<why>)` when built together; unstructured (pre-T44) rows load
and render verbatim (`#[serde(default)]`). The discovered and
pair-distilled writers fill the parts mechanically from their
facts; agent-written lessons (`memory.add`) keep their text and
parse an optional single-sentence `"When …"` prefix into
situation/action (multi-sentence agent prose stays free text —
never mangle-split). Evidence slices (tool-call content hashes
in turn order, answers never copied) append to the
`lesson_evidence` keyspace in the same transaction as the
upsert, capped at 8 rows per (lesson, session).

**Generalisation at write time.** A token that also appears in
the current task prompt (a year, an id, a number) is a task
parameter: inside paths/URLs/commands its digit runs become
role slots (`shop-<year from the task>.html`,
`--id <id from the task>`); a flag value names its flag's role.
A path segment that differs between this lesson's evidence and
an earlier same-scope lesson collapses to `{n}`
(`collapse_path_pattern`). A redacted `<value>` never reaches
stored text: the guard slots answer values by role, drops
`<value>` hops, and the shared validator refuses any surviving
placeholder (`redacted_value_placeholder`).

**Contrast gating.** An *auto-detected* lesson (discovered,
sub-trajectory — not agent-written, not verified, not `force`)
becomes injectable (`probation`) only with contrast evidence:
(a) in-turn recovery — a failing attempt followed by a success
of the same intent (the T35/T37 detectors; sub-trajectory
segments qualify by construction); (b) the trajectory contains
the shortcut path and the turn was costly (steps above the
scope p50 — the signal's task p50, resolved post-turn); or
(c) recurrence — the same normalised lesson proposed by ≥2
sessions in the same scope. Otherwise the row stores as a
`candidate` (`injectable = false`): never injected, listed by
`memory lessons --candidates`. Agent-written lessons are
exempt (the agent is the evidence); verified pair-distilled
lessons carry the pair contrast by construction. Candidates
are informational rows — they are ledgered with reason
`candidate`, never blacklisted, so a later recurrence can
still promote the text.

**Rejected ledger.** Every refused lesson (quality,
specificity, provenance) and every candidate demotion lands in
the `lesson_rejected` keyspace: normalised-text hash + scope +
reason + detail + time + hit count
(`primecortex_memory::lesson_ledger`). All writers consult it
before storing — a matching proposal drops silently with a
debug log line. Demotions by attribution call
`MemoryStore::ledger_reject(text, scope, reason, detail)`
(the seam T46 uses); `ledger_release` reopens a text for
human review. `memory lessons --rejected` lists the ledger;
`--candidates` lists candidate rows; the main listing shows
`candidate=true`, the structure parts, and evidence-row counts
(JSON mirrors them).

**Junk refused.** The shared validator additionally refuses:
retry lessons whose changed keys are only generic containers
(`actions`, `args`, `params`, `input`, `options`, `query`) or
whose subject is a batch/meta tool (`browser.run`,
`browser.cua`, `memory.*`, … — `batch_or_meta_retry`);
lessons whose action is only "retry / try again"
(`retry_only_action`); and path lessons naming only an entry
page (`index.html` — `entry_page_only_path`). The 5ad468d
shapes are refused outright: `"… '<value>' (path
`shop-2019.html`) …"`, `"… 'Catalogue' (path `index.html`) …"`,
and `"When `browser.run` fails …, retry it with changed
arguments (keys: actions) …"`. The good 2019/2022 shape stores
generalised: `shop-<year from the task>.html`.

**Honest limits.** Generalisation is syntactic (digit runs,
prompt-embedded tokens, flag hints) — a task parameter spelled
out as a word (`lamp`) is not slotted unless the prompt names
it; segmentation of a path segment with several digit runs
slots each run. The scope p50 for family (b) is the signal's
task-class median where the post-turn pass resolved one, else
the scope's stored-lesson injection median, else the 15-step
absolute floor — the same derivation as costly successes.

## 15. Attribution, external verdicts and utility-ranked injection (T46)

### Why helpful/harmful stayed 0 (evidence diagnosis)

On `evidence-t46/stores-5ad468d` (2 complete passes, 3 families):
every lesson with `injections > 0` has `helpful = harmful = 0`
and `unhelpful_injections = 0`. Injected lessons:

| Store (pass) | Lesson (short) | inj | followed (old) | outcome (old) | why counters stayed 0 |
|---|---|---|---|---|---|
| ci persist p1/p2/p3 | agent CI lesson (`./ci/test.sh --fast`) | 3 | no (exclusions removed `ci/test.sh` segments; args-only channel) | Unknown | no verification tool in browser/answer turns; bench grade never reached the store |
| ci persist p1/p2/p3 | auto path lesson (tools/helper.py …) | 3 | no | Unknown | same |
| ci persist p3 | verify-retry lesson | 2 | no | Unknown | same |
| archive-shop p1/p2/p3 | shop navigation lesson | 3 | no | Unknown | browser turns never carry verification evidence |
| json-flag-cli p1/p2 | `./tool --format=json` lesson | 3 | no | Unknown | shell check not in the verification allowlist (`./ci/test.sh`, `./tool` are not `cargo test`/`pytest`/…) |

Root causes: (1) `verified_success()` requires a verification
tool that ran and passed after the last mutation — browser and
answer-file tasks produce none, so the outcome was `Unknown`
for every injected lesson; (2) the followed proxy excluded all
trigger-context path segments (including the lesson's own
command) and never saw tool names; (3) the bench graded after
the run and never fed the grade back.

### Followed detection (T46)

Action tokens are extracted from the lesson text (commands,
flags, paths, URLs, link texts, tool names), normalised
(quotes, whitespace, `./` prefixes, backslashes), and matched
against later calls logged as `tool-name {arguments}`. The CI
lesson in instance 3 followed via `shell.run ./ci/test.sh --fast`
counts as followed (regression test on the real pair).

### External verdicts

Library: `record_session_verdict(store, session_id, verdict{passed, steps})`
(core; the harness-bench learning runner calls it after grading
each instance). CLI: `primecortex learning verdict --session <id>
(--passed|--failed) [--steps N]`. Idempotent: a second call for
the same session is a no-op with a message. The verdict
covers the whole session: turns appended later via
`run --session`/`run --continue` (W6 T49) belong to the
same session, so they neither re-attribute nor reset the
verdict.

### Efficiency-aware outcomes

- `helpful` = followed ∧ passed ∧ steps ≤ baseline
- `harmful` = followed ∧ (failed ∨ steps > 1.5 × baseline)
- `ignored` = not followed; anything else is neutral.

Baseline = median steps of earlier verdicted sessions in the
same scope in which the lesson was not rendered (≥2 required);
fallback = the task-p50 signal; otherwise neutral. In-turn
`verified_success` stays a valid pass signal.

### Utility keyspace and selection

Per lesson: `rendered`, `followed`, `helpful`, `harmful`,
`ignored`, `utility_sum` (baseline − steps when followed∧passed),
`n`. `memory lessons` exposes these plus
`Ignore Rate = ignored / rendered`.

Posterior expected utility = `(utility_sum + 2·prior) / (n + 2)`
(prior: agent-written 1.0, verified 0.5, auto 0.0) times scope
precision (followed/rendered, 0.5 at n=0), minus token-overlap
redundancy penalty vs already-selected lessons, plus a boost
for lessons naming the failing tool in failure contexts.
Early stop: posterior < 0 at n ≥ 3 is never selected. Probation
lessons get at most 1 exploration slot per turn.

Promotion: probation → active after ≥2 helpful. Demotion:
≥2 harmful, or posterior < 0 at n ≥ 3 (demoted lessons are
excluded from selection and offered to the ledger hook —
`LedgerRejectHook::ledger_reject`, a no-op shim until T44's
ledger lands).

## 15. Learn from external feedback (T53)

External feedback (a grade, a correction, the right answer)
now triggers learning. `learning verdict` carries it:

```
primecortex learning verdict --session <id> (--passed|--failed)
  [--steps N] [--feedback TEXT | --feedback-file PATH]
  [--needs-reflection] [--feedback-reflection off|auto|on]
```

Feedback is stored on the session's verdict record (4 KB cap,
UTF-8-safe truncation). Trigger rule (explicit flags only, no
keyword guessing): `--failed` under `auto`; `--passed` only
with `--needs-reflection`; `on` reflects whenever feedback is
present; `off` never. Config `feedback_reflection` resolves
flag > `PRIMECORTEX_FEEDBACK_REFLECTION` env > routing-config
key > harness.json key > `auto` (the same ladder as `review`).

One reviewer call (same model, transcript tail + feedback)
distils at most 3 typed items — `LESSON:` (situation/action/why,
injectable: an external failure verdict is contrast evidence),
`FACT:` (durable workspace/environment statement, stored as
kind `fact` scoped by the workspace fingerprint tag
`envfact:<fpws>`, evidence = source session id), and
`CORRECTION:` ("X is wrong, Y is right", stored as a fact with
importance 9). Lessons pass the T44 junk/generalisation gates
and the store's specificity/ledger/T52 dedupe on write; facts
pass the secret pre-check. The reflection is idempotent per
session (the verdict row is the marker), token-accounted, and
traced on stderr (`feedback reflection session=... tokens_in=...
tokens_out=...`). Fake providers persist nothing.

At turn setup, up to 8 currently-valid workspace facts rank by
the existing recall (BM25 + importance + recency) and inject
under "Known facts about this environment (from earlier
sessions):", token-capped by the shared learned-context
budget. A correction supersedes same-scope facts about the
same subject through the store's `supersedes` edges (closing
their bi-temporal validity windows), so schema drift replaces
old facts instead of competing with them; superseded rows
never ride any injection slot.

In-session form (generic, caller-owned): a continued session
(`run --session <id>`) whose user message opens with
`Feedback (passed=false steps=9): <text>` — or `run --feedback
"<text>"`, which prepends that block — runs the same
verdict + reflection path at the end of that turn.

### Unknown-outcome verdicts (T54)

Many feedback sources give only free text ("CORRECT! …",
"INCORRECT … the right answer is …") with no structured
grade. `learning verdict --session <id> --feedback <text>`
(without `--passed`/`--failed`) or the explicit
`--outcome unknown` spelling records outcome = unknown:
utility counters are NOT touched (tri-state `None`, T52), and
the reflection runs under `auto`/`on` with
`External verdict: unknown — judge from the feedback`. The
reviewer contract gains a leading `OUTCOME: passed|failed|unclear`
line (never counted as an item): `failed` (or unclear) stores
lessons/facts/corrections as before; `passed` stores FACT
lines only (facts-from-successes, same gates, cap 3) and
nothing else durable. The judgment is recorded on the verdict
row (`judged_outcome`, reporting only) and NEVER feeds the
T46/T52 utility counters — it is unverified. Conflicting
spellings (`--passed --failed`, `--passed --outcome unknown`)
exit 2. The in-session `Feedback (passed=...)` prefix stays
binary; unknown outcomes enter through the verdict CLI/library.

## 16. Side calls must survive reasoning models (T55)

Live probe (muse-ember-1.1): feedback reflection returned
`items_reply_chars=0 tokens_out=700` — the 700-token cap was
spent entirely on reasoning tokens, so nothing was stored.
The same small caps sat on every side call (reflect 400,
distill 400, compaction 1024, profile 1000, auto-review 64,
titles 1024), which is why reflections/playbook entries stayed
at zero. One policy now governs all of them
(`primecortex_provider::run_side_call`): floor 4096
(`PRIMECORTEX_SIDE_CALL_MAX_TOKENS` override, minimum 256),
`reasoning_effort = "low"` when unset, and one empty-output
retry at 2x (cap 16384) when completion is empty at >=90% of
the cap or finish = length, traced as
`side_call_budget_exhausted`. Main turns keep
`max_output_tokens` (default 16384); the T45 critic rides it.

### Durability gate, merge and capacity (T56)

Live store audit (40 questions): half the facts were one-off
results ("0.13 for Question 17 is wrong, 0.12 is right") taking
injection slots from durable schema knowledge. A generic
durability gate (`fact_durability`) now refuses fact/correction
texts whose content is only a result value tied to one specific
request — a request reference (question/item/task/request +
number, or compact `Q<digits>`) plus a value/answer, bare
wrong/right value contrasts, scoped-answer and computed-value
framings — UNLESS the text carries reusable shape (identifiers,
units, structure language). Mixed texts keep only the reusable
clause at a clean boundary (`, and `/`; `/`, with `/`: `).
Refusals ledger with reason `one_off_result`. On the 20 real
facts: 9 refused, 9 kept, 2 mixed (rule clause kept).

Duplicate facts in the same scope merge (token Jaccard ≥ 0.7
over identifiers + same polarity): confidence reinforces
0.5 → 0.65 → 0.8 (cap 0.9) and the session is recorded.
Capacity: ≤5 facts per passed reflection (`feedback_max_facts`),
≤3 per type otherwise; injection default 12 facts
(`env_facts_max`), ~1200-token budget (`env_facts_tokens`),
ranked by relevance × confidence × recency. The reflection
prompt now requires FACT/CORRECTION to transfer to other
future requests and names one good and one bad pattern.

### Episodic exemplars (T57)

Every verdict with feedback also stores one compact episode
(no model call): first user message (feedback prefix stripped,
600 chars), final attempt (600), outcome + judged outcome,
feedback (1200, often holding the corrected solution), session
id, timestamp, workspace fingerprint — in a dedicated
`episodes` table, idempotent per session. At turn setup the
top-k (default 3) most similar episodes inject after the facts
block under "Similar earlier requests in this environment, with
their outcome and feedback:" (~1500-token budget): BM25-lite
over request + feedback, plus a small recency term, corrected
(failed) episodes winning ties; the current session is always
excluded. Retention is 500 per scope, evicting oldest passed
first. Inspect with `primecortex memory episodes`.

### Sequence recency and drift demotion (T58)

Wall-clock recency fails when a long run finishes in minutes:
over 150 sequential requests every episode is minutes old, so
the 30-day decay could not tell recent regimes from stale
ones. Recency is now measured in SEQUENCE steps: one counter
per workspace scope (the `scope_seq` keyspace) advanced on
every verdict lesson/fact write and every episode store. Rows
written before that counter existed backfill lazily in
timestamp order and read as the oldest. Episode ranking is
BM25 plus `w*exp(-age/h)` with age in sequence steps, `w =
0.5`, `h = 20` (configurable weights in spirit: an episode 20
steps old still keeps about 37 percent weight, 60 steps about
5 percent), so a two-to-one BM25 gap still wins over recency
alone. On top of the top-k similar episodes, the R most
recent episodes (default 4, `episodes_recent`, flag
`--episodes-recent`, env `PRIMECORTEX_EPISODES_RECENT`) always
ride the injection, recent ones taking priority under the
token cap, rendered chronologically. Facts and lessons carry
an age label (learned N requests ago) and every facts/lessons
block states that recent evidence wins over older entries.

Contradiction demotion (separate `item_contradictions`
keyspace, utility counters untouched): when a session whose
rendered set included an item is judged failed, the item
gains a contradiction at the current sequence; a judged pass
records a re-confirmation. Two or more contradictions inside
the last 10 sequence steps with no later re-confirmation stop
the item injecting (facts filtered at collection, lessons
withheld at admission) until a passed session re-confirms it.
