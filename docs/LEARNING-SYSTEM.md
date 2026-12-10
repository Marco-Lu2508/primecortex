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
- **Paging**: `--page-budget N` / `$PRIMECORTEX_PAGE_BUDGET`
  (estimated tokens, > 0). Composes BEFORE compaction folding;
  compaction signatures are unchanged.
- **Opt-out**: `PRIMECORTEX_LEARNING=0|false|off|no` (case-insensitive)
  disables reflections, playbook and paging for the invocation.
- **Eval exception**: `primecortex eval` stays bit-stable by default
  (no reflections/playbook — scores must not depend on run history);
  it only applies a paging budget when one is explicitly configured.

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
- CLI: `primecortex playbook list|show <id>|prune`.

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
| Playbook distill | template fallback | provider drafts bullets |
| Playbook merge/prune | yes (delta, counters) | — |
| Skill retrieval | keyword default; cosine only with vectors | embedder optional |
| Paging | yes (explicit, reversible) | — |
