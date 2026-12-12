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
