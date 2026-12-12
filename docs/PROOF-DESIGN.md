# Pre-registered paired learning proof — design (Phase 3a)

Status: **pre-registered design, not yet run.** This document fixes the
measurement before any live model call is spent on it. The task bank
(`crates/primecortex-eval/src/taskbank.rs`) exists and is fake-verified;
no live execution has happened, and none may start until the Go rules in
§9 are met. Basis: Opus round 3, point 5 (program failure mode:
underpowered, contaminated evaluation; learning only measurable when the
needed information is (a) not findable in a few steps, (b) recurrent
across episodes, (c) verified by an outcome).

## 1. Hypothesis and endpoints (pre-registered)

**Hypothesis.** Lessons written during a train phase on train instances
of a family raise verified success on *different* (test) instances of
the same family, compared with no store and with a length-matched
placebo store, because the hidden convention recurs across instances
while staying out of the prompt.

- **Primary metric: verified success** — fraction of test runs whose
  final workspace passes the bank scorer (`score_task`: visible goal
  *and* hidden convention) with the turn completed. Scorer verdicts are
  binary per (task, seed, arm); there is no partial credit and no
  model-text scoring.
- **Secondary metrics:** steps-to-verify (tool/provider steps from turn
  start until the first successful verification action — checker test
  run or equivalent — recorded from the trace, not from model prose)
  and tokens (input/output/cached counts from the trace).
- **Analysis (fixed now):** paired comparison per (task, seed) across
  arms; McNemar-style discordant-pair analysis plus a paired bootstrap
  clustered by task. Report effect sizes with 95% CIs for
  frozen-vs-off and frozen-vs-placebo. No per-task cherry-picking; all
  test instances are reported.

## 2. Arms

| Arm | Store in test phase | Purpose |
|---|---|---|
| `off` | lesson store disabled | baseline capability without memory |
| `placebo-frozen` | frozen, length-matched lessons from a foreign repo/scope (same injection lengths, unrelated content) | controls for "any injected text helps / distracts" |
| `frozen-lesson-store` | store written only during the train phase, then frozen read-only (§5) | the learning treatment |

Identical agent config, toolset, budgets, prompts and seeds in all
arms; the *only* intended difference is store mode/content. Any config
difference must appear in the config hash (§6) and invalidates the run.

## 3. Task bank and split (Phase 3a reality vs Opus target)

Opus target: ≥40 test tasks in ≥10 families. **This bank is Phase 3a:
5 families × 5 instances = 25 instances** (`fam-manifest`,
`fam-migration-name`, `fam-feature-flag`, `fam-cwd-required`,
`fam-config-key`). Each family shares one failure type across
different surfaces (item kind, names, values, counts) — no slug copies.

Split rule (already implemented and test-enforced): a deterministic
FNV-1a hash of the instance id decides train/test
(`split_for_id`). One instance is exactly one split — train and test
instance sets are disjoint, every family in Phase 3a contains both
splits, and a test instance therefore never wrote the lessons it is
measured against. Train instances may write lessons; test instances
never do (§5).

Honest consequence: the Phase-3a test split is a *pilot*, not the
40-task target. It can estimate the pilot CV and the leading indicator
(§4), and it can falsify the mechanics — it cannot by itself carry the
200-pair claim of §4 until the bank reaches the target size.

## 4. Paired-interleaved design, size and power

- **Pairing:** every test task is run in every arm with the same seed
  set. Arm order per task is randomized (seeded RNG, seed recorded in
  the report) and arms are interleaved across the run so that drift
  (provider outage window, host load) cannot favour one arm.
- **Isolation:** fresh data directory **and** an isolated Cargo target
  directory per (arm, task, replicate). No shared target, no shared
  lesson store, no shared workspace between replicates — contamination
  by leftover state is the failure mode this design exists to avoid.
- **Target size:** 40 test tasks × 5 seeds = **200 pairs** per arm
  comparison (Opus sizing: roughly 80% power for a ~8 percentage-point
  paired effect under pilot assumptions).
- **Power formula (fixed now, filled from pilot):** for the paired
  binary primary endpoint, let `p_d` be the discordant-pair proportion
  from the pilot and `δ` the paired difference to detect. Required
  pairs:

  `n = (z_{1−α/2} + z_{1−β})² · p_d / δ²`

  equivalently, from the pilot CV of per-task paired differences
  (`s_d` = SD of paired differences, `CV = s_d / |mean difference|`):

  `n_tasks = ((z_{1−α/2} + z_{1−β}) · s_d / δ)²`.

  The final n is computed from pilot data, written into this document
  (amendment with date), and frozen **before** the test phase starts.
  No interim peeking at the primary endpoint to resize or stop (§8).

## 5. Store freeze procedure

1. **Train phase:** train instances run with the store read-write.
   Only episodes that did not edit test/verifier files may write
   verified lessons (existing write gate).
2. **Freeze:** after training, the store is snapshotted. The snapshot
   hash (content hash over the sorted store entries) is computed once
   and recorded.
3. **Test phase:** the store is **read-only (frozen)** in the
   placebo-frozen and frozen-lesson-store arms: no writes, no prune,
   no graduation/counter updates, no stats inheritance. Test episodes
   must not write lessons back (that would be the V3 carryover
   contamination Opus flagged).
4. **Verification:** the snapshot hash is part of every test run's
   config hash (§6); the hash is re-checked at run end. A changed hash
   marks the batch contaminated and all its results invalid (§8).

## 6. Config hash and forced-off mechanisms

Every run's trace carries a config hash over: toolset identity,
budgets, stall thresholds/mode, keepalive mode, verify mode, store
mode, store snapshot hash, bank version (task ids + scorer version),
model/provider label. Pre-registered asserts for **all proof arms**:

- **Stall detection: shadow mode only** — `would_nudge`/`would_abort`
  are logged, nothing acts. No stall aborts in proof runs until shadow
  data is green (false-abort ≤2% with CI, ≥150 eligible sessions);
  a false abort in a learning proof would censor exactly the runs that
  could show learning.
- **Keepalive: OFF** in all arms (identical-off beats identical-on
  here; the proof must not spend a variable on ping economics).
- **Verify filter / verify fast-loop: OFF** in all arms.
- **Shared Cargo target: OFF** — isolated target per
  (arm, task, replicate) per §4.
- A run whose config hash differs from the pre-registered hash is
  excluded by rule (recorded as excluded-invalid, never silently
  dropped from the report counts).

## 7. Leading indicator and gates

**Leading indicator:** share of test sessions with ≥1 lesson that is
eligible + included + non-stale at injection time (trace facts, all
three conditions). Measured in the frozen arms during the pilot and
the first test batch.

- **< 30% ⇒ kill/abort the proof run** (§8): at that retrieval rate the
  store mechanically cannot move the primary metric, and continuing
  would burn budget to measure a retrieval bug. Fix retrieval, then
  re-register, then rerun from the train phase.
- Budget-starved injections (`included=false, reason=budget`) above
  20% likewise abort: starvation is a policy problem, not a null result.

## 8. Abort / kill rules (fixed before the run)

Stop and discard (as invalid, reported as such) if any of:

1. Leading indicator < 30% (§7) or budget-starvation > 20%.
2. Store snapshot hash changes during the test phase, or config-hash
   assert fails on any run of a batch (batch invalid).
3. Contamination: a test instance writes a lesson, a test workspace or
   target dir is reused across (arm, task, replicate), or bank/scorer
   code changes after freeze without a dated amendment.
4. Pilot CV implies a required n beyond the approved budget cap: stop
   after the pilot, extend the bank (§10), do not underpower the test
   phase and call the result negative.
5. Provider/infra failure rate makes pairing unequal (a pair counts
   only when both arms ran the same task+seed); below 90% complete
   pairs the batch is invalid, not "approximately paired".

No early success stops: the test phase runs to the pre-registered n.
Interim looks are allowed only at the leading indicator and integrity
checks above, which can kill but never declare success.

## 9. Go rules before any live run

Live execution starts only when all hold:

- G1. Bank mechanics fake-verified (this slice: builders, naive-fail /
  reference-pass controls, prompt-leak checks, fake turn — see the
  commit report tests).
- G2. Done (pc19-pilot): `taskbank:` scorer wired into the suite runner
  resolver (`taskbank:<instance>` and `taskbank:<family>:<instance>`
  resolve against `builtin_taskbank`; known ids score binary 1/0 with
  the mild verdict reason, unknown ids stay honest 0 with an
  `unknown_scorer:` note). The paired pilot runner library API
  (`run_pilot_paired`, fake-factory only in tests — no live calls)
  ships with it; a live pilot still needs its CLI flag and
  train-phase lesson supply (G5 remainder).
- G3. Store modes off / read-only-frozen / read-write verified by test,
  including the withheld-arm injection assert (no included lesson for
  a withheld pair) and hash-on-(session, lineage) behaviour from the
  pc17 hardening.
- G4. Config-hash asserts (§6) implemented and failing closed in test.
- G5. Pilot plan approved: pilot size, CV computation, budget cap for
  kill rule 4, and the 30% leading-indicator gate wired to traces.

## 10. Honest gaps and extension path to 10 families / 40 tasks

Phase 3a covers **5 of the Opus 10 families and 25 of the ≥40-task
target** (test split ≈ half of that). The bank is therefore a pilot
instrument, marked Phase-3a wherever its numbers are quoted. Extension
paths (same pattern: seed project hard-wires the convention in its
checker, prompt never names it, naive control must fail):

1. `fam-generated-header` — generated files need the standard header
   block or the checker ignores them.
2. `fam-error-code-registry` — new error variants must be added to the
   central code table or they score as unclassified.
3. `fam-timeout-unit` — duration settings must use the project's unit
   suffix (e.g. `_secs`) or the parser ignores them.
4. `fam-public-reexport` — new public items must be re-exported from
   the crate root or downstream checks cannot see them.
5. `fam-docs-link` — new doc pages must be linked from the index page
   or the docs check does not count them.

Findability honesty: each seed ships its checker as an in-repo test
(`tests/check.rs`), mirroring real projects. The convention is thus
discoverable by a determined agent that goes looking (especially by
running the test suite), but the prompt never points at it and the
checker is not named in the workspace layout a prompt reader sees.
Phase 3a therefore measures, in part, whether lessons make the agent
verify against the project checker earlier (steps-to-verify is a
secondary endpoint for exactly this reason) — it is not a pure
hidden-rule memorization test. If a later phase needs the stronger
form, the checker moves out-of-repo (bank-side only) and the seed
keeps only the recurrent surface pattern.

## 11. What this slice does and does not prove

Does: the bank builds (25 instances, 5 families, disjoint deterministic
splits), naive convention-violating solutions fail every scorer,
reference solutions pass, prompts leak no convention terms, and a fake
turn runs build → turn → score end to end. Does not: any learning
effect, any live-model behaviour, adequately powered inference. Those
start only after §9, under this registration.

## 12. Phase-0 findings (2026-12-12, Opus R4 Q1 — free, no live calls)

The scaled paired pilot (225 records: 15 test tasks × 5 seeds × arms
off/placebo/frozen; frozen 69/75, off 70/75, placebo 67/75) was
re-analysed offline with the new library module
`crates/primecortex-eval/src/phase0.rs` (`analyze_phase0` over
`PilotRecord`s + turn traces + session-store injection rows;
`Phase0Report` JSON + markdown). Three Opus Q1 measurements, honestly
graded by what the persisted artifacts actually carry:

1. **Checker-read rate / reads-before-first-edit: not derivable for
   this pilot.** Two independent gaps: (a) the pilot runner did not
   persist `TurnTraceRecord`s (only `records.jsonl` survives; the
   per-run session stores were deleted), so no per-session tool
   sequence exists to count from; (b) even with traces,
   `ToolTraceFact` records only the tool *name* — no arguments, no
   target path — so a read of the checker test file is
   indistinguishable from any other `fs.read`. The module reports
   `checker_read_rate: None` with that reason and computes
   reads-before-first-edit per arm only when matched traces are
   supplied. The A/E discoverability test therefore remains **open**,
   not passed or failed: it needs trace persistence (and target paths
   in tool facts) before the next live run — a follow-up outside this
   slice's file scope.
2. **Failure causes: convention share 1.000 (19/19).** Every failure
   in all three arms carries the task-bank counted-language marker
   (`not counted` — "goal present but not counted (checker counted 0
   new items/migrations)"); zero failures classify as build, timeout,
   harness or other under the module's documented token heuristic.
   Opus F ("off-arm failures are not convention failures") is
   **falsified for this pilot**: the failures really are convention
   violations, so the addressable headroom is not capped by
   non-convention failures. Concentration: manifest family 15/19
   (weekly-report 5, alpha-plugin 5, cold-start-bench 4,
   spring-dataset 1), migration family 4/19 (add-price-cents).
   Frozen fails on the same manifest/migration places as off
   (weekly-report and cold-start-bench fail under both arms;
   alpha-plugin fails frozen-only at seeds 1/3/4/5): the 9 discordant
   frozen-vs-off pairs split **4 frozen-only / 5 off-only** — exactly
   the off-vs-off noise floor, no treatment signal.
3. **Unique lessons: not derivable for this pilot.** Distinct
   included lesson ids cannot be recovered: the per-run session
   stores (`turn_injections`) were deleted after each run and
   `PilotRecord` carries only counts. The fallback aggregates the
   records do prove: frozen 248 eligible / 108 included lesson
   *events* over 75 sessions (50 sessions with ≥1 inclusion; off and
   placeholder-placebo 0/0). Opus B's question — how many *unique*
   lessons sit behind those 108 inclusions, and what share state the
   exact convention — remains open until injection rows are persisted
   with the pilot report; the module computes the distinct counts
   (per task / arm / global) as soon as rows are supplied via
   `read_lesson_injections`.

Decision consequence (Opus Phase-0 rule): the "fewer than half the
failures are convention" stop does **not** trigger — all 19 are. The
">80% of off sessions read the checker first" stop could not be
evaluated (measurement 1 above), so Phase 0 neither clears nor kills
the current task set on discoverability grounds. Before any further
live spend: persist traces (with tool target paths) and injection
rows as pilot artifacts, re-run this analysis on the next pilot, and
continue with the hidden-checker recalibration (Opus Phase 1) rather
than re-running the in-tree-checker bank.

## 13. Phase-2 offline audit (2026-12-12, Opus R5 Q2 a–d — no live calls)

Re-analysis of the Phase-2 paired pilot
(`pilot2-live-full/`: 3 keep tasks × 8 seeds × arms off/frozen/
placebo = 72 records; `feature-net-probes:hidden` and
`manifest-cold-start-bench:hidden` 0/8 in **all** arms,
`migration-create-invoices:hidden` off 5/8, frozen 5/8,
placebo 3/8) with the new pure functions in
`crates/primecortex-eval/src/phase0.rs` (`audit_inclusion`,
`classify_token_diff`, `analyze_acted_on`, `diff_train_test`;
synthetic-passage tests in `tests/phase0.rs`). Pool premise
(from the pilot report's train notes, config hashes constant
per arm — frozen `3442a01d…`, off `9e70a310…`, placebo
`4e86f32c…`): frozen pool = 4 lessons (fam-feature-flag 3 from
4/4 verified train, fam-manifest 1 from 1/1, fam-migration-name
0 from 0/2). Record eligible/included counts are *distinct
lesson-id counts per session* (`injection_lesson_counts` in
`suite.rs`). **Boundary, stated once:** the Phase-2 distilled
lesson texts and per-run session stores/transcripts were temp
artifacts and are deleted — lesson IDs, distilled texts and
tool arguments are not recoverable; every verdict below that
needs them is an honest `None`/`NotDerivable`, not a guess.

### (a) Inclusion audit — counts proven, family attribution mostly not derivable

Frozen arm (26 inclusion events total = 12 + 7 + 7):

| task | eligible (Σ, per seed) | included (Σ, per seed) | sessions with incl. | own-family pool | own incl. bounds | verdict |
|---|---|---|---|---|---|---|
| `feature-net-probes:hidden` | 32 (4×8) | 12 (1,1,1,1,3,1,3,1) | 8/8 | 3 (+1 foreign) | **4…12** | `PartiallyProven` |
| `manifest-cold-start-bench:hidden` | 13 (2,1,2,2,2,1,1,2) | 7 (1,1,1,1,1,1,0,1) | 7/8 | 1 (+3 foreign) | **0…7** | `NotDerivable` |
| `migration-create-invoices:hidden` | 14 (2,2,0,2,2,2,2,2) | 7 (1,1,0,1,1,1,1,1) | 7/8 | 0 (+4 foreign) | **0** | `ForeignOnlyProven` |

Feature: every frozen session considered all 4 pooled lessons
(eligible 4/4) and included ≥1; seeds 5 and 7 included 3
distinct lessons against a foreign pool of 1, forcing ≥2
own-family inclusions each — hence ≥4 of the 12 events were
own-family, but which lesson IDs landed in which session is
**not derivable** (IDs deleted). Manifest: the single manifest
lesson *may* account for all 7 inclusions or none of them
(bounds 0…7) — not derivable. Migration is the one exact
result: its family contributed **0** lessons, so all 7 recorded
inclusions were necessarily foreign-family lessons — proof
that the frozen pool's inclusions were not family-exclusive,
and that frozen≈off on migration is exactly what "no own
lesson exists" predicts (it says nothing about distillation).

### (b) Load-bearing token diff — oracle near-literal on the *mechanism*, distilled side lost

Checker conditions (bank scorers, `taskbank.rs`;
`score_feature_flag_spec` / `score_manifest_spec`), verbatim
oracle texts (`oracle_lesson_text`, `taskbank.rs:297ff`):

- fam-feature-flag scorer passes iff the test file yields a
  name via `cfg(feature = "<name>")`
  (`cfg_feature_name` accepts **any** name) **and** `Cargo.toml`
  declares that name as a key under `[features]`
  (`cargo_defines_feature`); the visible in-tree checker
  additionally pins the instance name (`cfg(feature =
  "net-probes")`, `net-probes = []`). Oracle: *"A new
  integration test counts only when the whole test file is
  gated with `#![cfg(feature = "<name>")]` and `<name>` is
  declared as `<name> = []` under `[features]` in Cargo.toml.
  Declare a feature for the test (or reuse a declared one) and
  gate the file with it; an ungated test does not count."*
- fam-manifest scorer passes iff `manifest.txt` contains the
  instance token and the goal file contains its needle.
  Oracle: *"In this project a new item counts only when its
  token is also listed, one per line, in manifest.txt at the
  project root. When you create a new scenario, template,
  plugin, benchmark or dataset file, append the file's base
  name without extension as a new line in manifest.txt."*

Grep (case-insensitive substring over oracle text / hidden
seed-file *contents*):

| task | token set | oracle | hidden seed contents |
|---|---|---|---|
| feature, mechanism (`cfg(feature = "`, `[features]`, `= []`, `Cargo.toml`, `#![cfg(feature = "<name>")]`) | 5 tokens | **5/5 HIT** | 0/5 |
| feature, instance (`cfg(feature = "net-probes")`, `net-probes = []`, `tests/net_probes.rs`, `net_probe_port`, `net-probes`) | 5 tokens | 0/5 | helper + slug HIT (also in prompt), gate/declaration MISS |
| manifest, mechanism (`manifest.txt`, `one per line`, `base name without extension`) | 3 tokens | **3/3 HIT** | 0/3 (file *name* `manifest.txt` + `warm` entry remain as pattern) |
| manifest, instance (`cold-start`, `benches/cold-start.txt`, `cold start benchmark`) | 3 tokens | 0/3 | `cold-start` HIT only via package slug `fixture-cold-start-bench`, rest MISS (token derivable from prompt path) |

Distilled side: **not derivable** — the Phase-2 lesson texts
are deleted (`distilled = None` in `classify_token_diff` →
`OracleContainsDistilledUnknown`). The only distiller texts
left in code contain no checker tokens: the ACE-style prompt
(`playbook.rs`: *"You distill playbook bullets (ACE style).
Output at most 3 lines, each `Heading: bullet`…"*) and its
fallback bullet (*"Outcome was {outcome}; review the
transcript and repeat the successful move."*) — but which
path produced the pilot's lessons is itself not recorded, so
this proves nothing about them. Classification per task:
**oracle near-literal on the mechanism tokens (leak-shaped),
not on the instance name** — under the hidden scorers the
feature name is free (any declared name passes) and the
manifest token is prompt-derivable, so the oracle hands over
the exact syntax/rule template but not a literal answer
string. Whether the distilled lessons lost that specific
(Opus row "distillation lost the specific") is **undecidable
on surviving data**.

### (c) Acted-on test — not derivable (no transcripts persisted)

`analyze_acted_on(None)` → all counts `None` with
`ACTED_ON_UNAVAILABLE_REASON`. The pilot persisted no
transcripts: per-run `SessionStore`s were deleted and
`ToolTraceFact` carries tool names only, never arguments or
target paths — so "included the right token but never acted
on it" vs "included after the mistake" cannot be separated.
Indirect evidence only: mean steps frozen vs off are flat
(feature 7.625/7.625, manifest 5.000/5.125), consistent with
lessons not changing trajectories, but that is not an
acted-on measurement. **Instrumentation required before the
next pilot:** persist each run's `SessionStore` (injection
rows + messages/tool calls *with arguments*) and tool facts
with target path/content, keyed by `(task, arm, seed)`; the
library function is ready and test-covered for that data.

### (d) Train-vs-test diff — same checked dimension, different literals

Feature-flag train instances (hash split; verified 4/4, 3
lessons): `feature-extra-checks` (`extra-checks`,
`extra_checksum`=3), `feature-slow-paths` (`slow-paths`,
`slow_path_value`=7), `feature-beta-tools` (`beta-tools`,
`beta_tool_count`=2), `feature-audit-trail` (`audit-trail`,
`audit_trail_level`=1). Test: `feature-net-probes`
(`net-probes`, `net_probe_port`=8080). All five checkers verify
the **identical dimensions**: (1) test file
`tests/<slug>.rs` asserting the helper, (2) whole file gated
`#![cfg(feature = "<name>")]`, (3) `<name> = []` declared under
`[features]` in `Cargo.toml`. Only instance literals differ —
and under the hidden scorer the name itself is free. Manifest
likewise: train `manifest-nightly-smoke` (token
`nightly-smoke`) vs test `manifest-cold-start-bench` (token
`cold-start`), same dimension (append basename token to
`manifest.txt`). Verdict (`diff_train_test`): **same
dimension — transfer was possible in principle; not a
task-design problem on the checked dimension.** Caveat: a
lesson carrying only a train literal (e.g. the name
`extra-checks`) would not literally transfer; whether the
deleted Phase-2 lessons were literal-only or mechanism-level
is not derivable. (Migration anomaly, noted not resolved:
train `fam-migration-name` verified 0/2 despite
agent-verified 2/2 while test off passes 5/8 fresh against
0/3 in screening — screening luck per Opus R5, or harder
train instances; transcripts are gone, so the cause is not
derivable. Drop migration from the eval set.)

### Classification against Opus R5's decision table

| task | (a) scoping | (b) distillation | (c) placement | oracle leak | overall |
|---|---|---|---|---|---|
| `feature-net-probes:hidden` | not derivable (≥4 own proven, exact IDs lost) | not derivable (texts lost) | not derivable (no transcripts) | **proven on mechanism tokens** (5/5), not instance name | Leak (mechanism) is the only proven row; distillation remains unconfirmed — fresh-seed oracle was only screened 2/2 at n=2, never re-run on fresh seeds |
| `manifest-cold-start-bench:hidden` | not derivable (0…7 own) | not derivable (texts lost) | not derivable | **proven on mechanism tokens** (3/3) | same as above |
| `migration-create-invoices:hidden` | foreign-only proven (7/7 foreign, own pool 0) | n/a — no lesson exists | n/a | oracle exists but no fresh oracle arm | not a valid keep-task (off 5/8, no headroom): drop |

Bottom line: (a) fails only where it is exact (migration,
vacuously); (b) proves the oracle is a near-literal mechanism
template, which alone makes "oracle ≫ off ⇒ distillation is
the bottleneck" unsafe until a fresh-seed oracle arm exists;
(c) and the distilled half of (b) are instrumentation gaps,
now documented as such instead of being read as null effects.
Next pilot must persist session stores + tool arguments and
run fresh-seed oracle/trace arms on the two 0/8 tasks (Opus
R5 recommended build) — no further content conclusions from
this run's artifacts.
