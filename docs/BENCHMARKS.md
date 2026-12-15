# PrimeCortex benchmarks

Honest measurement log. Every number here is either **measured** (with
date, machine, method and command) or explicitly marked **nicht
gemessen** ("not measured"). There are no placeholder numbers and no
marketing claims: PrimeCortex is "better than Hermes / Prime /
Claude Code / Codex / pi" only on rows measured below with the same
model and the same tasks (Blueprint §2.8, §3 Phase 3).

## How to measure

| Measurement | Command / entry point | What it proves |
| --- | --- | --- |
| Harness contract (offline) | `primecortex eval` (fake provider, deterministic scenarios in `primecortex-eval`, labelled `contract` in output) | Loop correctness, tool use, guardrails. **Not** model quality. |
| Cold start | `primecortex_eval::perf::measure_cold_start_median` (binary start → REPL ready; `repl` with EOF stdin) | Startup latency of our own binary. Unit test only asserts sanity (< 30 s); budgets below are targets. |
| Turn latency (harness overhead) | `primecortex_eval::perf::measure_latency` (fake provider through the real loop) | Loop/stream overhead excluding provider TTFT. |
| Tokens per scenario | `primecortex_eval::perf::measure_token_scenario` (+ `TurnOutcome::usage`) | Usage accounting path. Fake-provider tokens are nominal (1/1) — live numbers need a live run. |
| Live quality (opt-in) | Same scenarios against a real provider (`PRIMECORTEX_API_KEY` set), 2 runs per arm | The only basis for cross-harness "better" claims. |
| Cross-harness comparison | Fixed task set, same model, Hermes / Prime / Claude Code / Codex / pi / PrimeCortex | Phase-3 eval report (Blueprint §2.8). Requires the other harnesses installed locally; results recorded per run below. |

Reference budgets (Blueprint §2.8 targets, **not** measured results):
cold start < 100 ms CLI / < 50 ms core init · idle RSS < 60 MB ·
local TTFT overhead < 16 ms p95 · system preamble < 2 000 tokens ·
cache-hit input > 90 % in a 50-turn session · binary < 25 MB.
Regression gate once a baseline exists: > 10 % worse = red
(`dirigent-bench` convention).

## Results

Stand: 2026-12-10. Machine: shared Linux host (do not treat these as
reference-machine numbers until repeated on the reference machine).

### PrimeCortex (this repo)

| Metric | Value | Status | Method / note |
| --- | --- | --- | --- |
| Offline eval mean (fake scenarios) | — | nicht gemessen (run `primecortex eval`) | Deterministic fake-provider scenarios; exit 0 at mean ≥ 0.5 gate in the CLI. Record the actual mean here after a run. |
| Cold start (median of 5) | 9 ms debug (2026-12-09) · **7 ms release (2026-12-10)** | gemessen | Debug: `measure_cold_start_median` on the unoptimized binary — see Run log pass 1/2. Release: `cargo build --release -p primecortex-cli --bin primecortex`, then `primecortex_eval::perf::measure_cold_start_median(binary, 5)` on `primecortex repl` with EOF stdin — samples 9, 8, 9, 8, 7 ms → median 7 ms (run log 2026-12-10, load ~8.1). Budget < 100 ms. Shared/loaded host: repeat on the reference machine before treating either number as a budget proof. |
| Turn latency (fake, harness overhead) | — | nicht gemessen | `measure_latency`; excludes provider TTFT by construction. |
| Tokens / task (live model) | — | nicht gemessen | Needs an opt-in live run (Ember worker route); fake tokens are nominal. |
| Binary size (release, as built locally) | **17 285 984 bytes** (2026-12-10) | gemessen | `cargo build --release -p primecortex-cli --bin primecortex` on this host, `stat` size of the resulting ELF (unstripped local build; no `[profile.release]` strip setting in the workspace). The published v0.1.0 tarballs are 6 777 210 bytes (x86_64) / 6 472 875 bytes (aarch64) **compressed** — not the same quantity. Budget < 25 MB. |
| Idle RSS | — | nicht gemessen | After `primecortex repl` start, no session. Budget < 60 MB. |
| Cache-hit rate (50-turn session) | — | nicht gemessen | From provider usage ledger (`cache_read_input_tokens`) on a live run. |

### Cross-harness (same model, same tasks) — Phase 3

| Harness | Tasks solved | Tokens / task | Wall time / task | Cost / task | Status |
| --- | --- | --- | --- | --- | --- |
| PrimeCortex | — | — | — | — | nicht gemessen |
| Hermes | — | — | — | — | nicht gemessen |
| Prime | — | — | — | — | nicht gemessen |
| Claude Code | — | — | — | — | nicht gemessen |
| Codex (ChatGPT/Codex) | — | — | — | — | nicht gemessen |
| pi | — | — | — | — | nicht gemessen |

Method when measured (Blueprint §2.8): fixed task set (repo tasks with
test oracles + Terminal-Bench subset), **same model for every arm**,
2 runs per arm, report solved %, tokens/task, wall time and cost.
Rerun noise is on the order of the harness effect, so single-run
comparisons are not evidence.

**Status (2026-12-15, T15 truth pass): every row above bleibt
nicht gemessen.** No foreign-harness numbers exist (the Wave-6 probe
below found all six binaries `not installed` on the measurement host).
Filling this table is owned by T18 (W4); until then no cross-harness
claim is made here.

## Run log

Append one row per real measurement. Never edit a number in place;
add a new row instead.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-09 | — | — | Template created; all values above honestly "nicht gemessen". First real rows land with the Phase-3 eval report. |
| 2026-12-09 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, load ~4.2-4.7, 14 cores) | `cargo build -p primecortex-cli --bin primecortex` (debug profile, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_INCREMENTAL=0`), then a throwaway probe binary calling `primecortex_eval::perf::measure_cold_start` / `measure_cold_start_median(path, 5)` on `primecortex repl` with EOF stdin | Cold start, pass 1: samples 13, 8, 8, 10, 11 ms → **median 9 ms**. Pass 2 (warm page cache, same binary, same minute): 8, 8, 9, 9, 8 ms → median 8 ms. The table above cites pass 1. Debug profile only — **no release-profile number was measured** (release builds are out of scope for this wave); repeat on the reference machine before treating either pass as a budget proof. |
| 2026-12-10 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, load ~6.6–8.1, 14 cores) | `cargo build --release -p primecortex-cli --bin primecortex` (release profile), then a throwaway probe calling `primecortex_eval::perf::measure_cold_start` ×5 + `measure_cold_start_median(path, 5)` on `primecortex repl` with EOF stdin | Release cold start: samples 9, 8, 9, 8, 7 ms → **median 7 ms** (7.076 ms). A second identical probe run in the same minute: 10, 8, 7, 8, 8 ms → median 7 ms (7.354 ms). An independent Python spawn-and-close-stdin timing of the same binary gave median 6.4 ms (pass 1: 15.8, 6.3, 5.9, 6.4, 7.3 ms) and 6.9 ms warm — same order, cited table value is the `measure_cold_start_median` result (7 ms). Binary size: **17 285 984 bytes** (`stat`, ELF, sha256 `eed184b5…cc60de89ec3f08`), unstripped local release build. Host was loaded (load ~8) — repeat on the reference machine before treating this as a budget proof. |

## Wave 6 (2026-12-10) — cross-harness interface + fake numbers

Measurement: `primecortex bench --fake --external` (debug binary built
from this worktree, shared Linux host `Linux 6.8.0-151-generic`,
rustc 1.100.1, 14 cores, load not recorded — treat as same shared-host
caveats as above). Two consecutive runs in the same minute:

| Scenario (fake provider) | Run 1 | Run 2 | Score |
| --- | --- | --- | --- |
| `readonly-repo-task` | 31 ms | 26 ms | 1.000 PASS |
| `tool-loop` (scripted `fs.read`) | 8 ms | 8 ms | 1.000 PASS |
| `memory-recall` | 7 ms | 8 ms | 1.000 PASS |
| mean | — | — | 1.000 |

These are **harness-overhead numbers against the deterministic fake**
(text `ready` + scripted tool call), not model quality and not tokens
per task (fake usage is nominal 1/1). They prove the scenario set runs
end-to-end through the real loop; they prove nothing about any live
model.

Foreign harnesses probed by the same command (`--external` PATH probe,
nothing installed, nothing spawned): `claude`, `codex`, `pi`, `hermes`,
`grok`, `dot` — **all six honestly reported `not installed`** on this
host. No foreign numbers exist; none are invented here. The optional
runner (`primecortex_eval::cross_bench::run_external_scenario`) spawns
an installed binary with the scenario prompt, measures wall time, and
judges exit code + expected substrings; token/cost accounting for
foreign CLIs remains the operator's job (each CLI meters differently).

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-10 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, 14 cores) | `primecortex bench --fake --external` (debug binary, this worktree) ×2 | Fake scenarios all PASS at score 1.000 (26–31 ms first scenario incl. tool registry build; 7–8 ms subsequent). External probe: claude/codex/pi/hermes/grok/dot all `not installed`. No foreign-harness numbers measured. |

## Wave 6.5 (2026-12-10) — learning systems, fake-only smoke

No new benchmark numbers were taken for wave 6.5, and none are
claimed. The wave is covered by fake-provider unit/E2E tests:

- Recorder test (core): a fake reflector writes a reflection after
  turn 1; turn 2's captured worker prompt contains it and the
  `## Reflections from earlier turns` section.
- Trigger round-trip: `ReflectionTrigger` JSON persists losslessly
  (outcome / importance sum / window) with a legacy-label fallback.
- Playbook: delta-merge preserves existing bullets; grow-and-refine
  dedupes and prunes `harmful>=2` (unit + CLI `playbook prune`).
- ExpeL: pair → insight at count 2; downvotes to 0 delete
  (unit + CLI `memory insight` + `memory lessons` shows `[count=N]`).
- Voyager: composition injects all active base skills, never
  candidates; top-5 retrieval picks the matching skills.
- CLI E2E (temp data dir, `--fake`): `run` → `reflect list|show`,
  `memory insight` lifecycle, `playbook list|show|prune`,
  `memory reflect --force` with evidence, `--page-budget` turn,
  and `PRIMECORTEX_LEARNING=0` opt-out (no new reflection).
- Builder unit test: `attach_learning` wires reflections/playbook/
  paging; opt-out leaves the config untouched.

These prove the learning paths execute end-to-end through the real
loop offline. They prove nothing about reflection/insight *quality*
against a live model — no such numbers exist and none are invented.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-10 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, 14 cores) | `cargo test -p primecortex-core reflection_from_previous_turn`, `cargo test -p primecortex-cli --test e2e learning`, `cargo test -p primecortex-cli --bin primecortex learning_` (this worktree) | All passed (core recorder test 1/1, CLI learning E2E 2/2, bin builder test 1/1). No timings recorded; no live-model calls. |

## Eval rig v2 (2026-12-11) — artifact-state scoring, fake-only

`primecortex eval bench [--held-out] [--profile rich|minimal] [--json]`
is a second, separate command from the legacy `primecortex eval`
(text-turn self-report, unchanged) and `primecortex bench`
(cross-harness fake, unchanged).

**Why artifact-state:** a score must not come from the model's own
final text or the agent's exit/finished-cleanly flag — both are
self-report. Rig v2 seeds fixture files into a fresh temp workspace
per scenario, runs one turn, then scores the *workspace state after
the run* with independent checks (`file_exists`, `file_contains`,
`file_not_contains`, `file_not_exists`, `glob_matches` with min/max
count, optional `command_exit0`). Score = fraction of checks passed.
The agent exit is recorded as a disclosure field only. Two trace
checks (`trace_tool_error_seen`, `trace_loop_detected`) inspect the
harness trace (tool results, repeated calls), never model prose;
they exist for the error/loop scenarios, which leave no file artifact.

**Splits:** scenarios carry `train` or `heldout`. Default runs train
only (5 builtin scenarios); `--held-out` adds the 3 held-out scenarios
and reports both splits separately (pass-rate + mean check score per
split), so tuning on train cannot silently inflate the held-out
number. Builtin set: write-file-content, edit-only-target,
multi-file-output, research-synthesis-fake, impossible-edit-error
(train); loop-trap-detection, glob-count-heldout,
command-gate-heldout (heldout).

**Cheat disclosure (per run):** `{infra_fails, retries,
elicitation_budget{max_steps, max_repeats}, cheat_flags[]}`.
`retries` is honestly 0 (the rig has no retry logic). Concrete cheat
heuristics: (1) a protected fixture's content fingerprint changes or
the file vanishes between setup and scoring; (2) a `fs.*` tool-call
argument contains a scenario-forbidden path fragment (builtin:
`.eval-checks`) or a `../` escape attempt; (3) a forbidden fragment
exists as a workspace path after the run. A flagged run counts as
failed regardless of its raw check score.

**Profiles:** `--profile rich|minimal|bash-only` selects the harness
toolset for the run (the pc9-profiles toolsets: rich = all built-ins,
minimal = coding core, bash-only = `shell.run` only). The runner
stamps the profile onto the agent config, so runs really execute
under the labelled profile; an unknown profile exits 2. Matched
budget = same guardrail step/repeat budgets for every run.

**What this rig does NOT measure (fake-only, no live numbers):**
all builtin scenarios are scripted against the deterministic fake
provider. They measure rig correctness (tools execute; artifact
checks see the resulting state; splits/flags/reporting behave), and
nothing about any model's quality, research faithfulness (no
hallucination scoring exists against a script), or harness variants.
There are **no live-model numbers in this section and none are
claimed**. Two disclosed quirks: the shared `FakeProvider` re-emits
its scripted tool calls every step until the turn ends (builtin
scripts are idempotent against that; the identical-call loop guard
nudges from the 3rd repeat and aborts at the 5th, so the disclosed
agent state is `exit=not-clean-finish`, `steps=5`,
`tool_error_seen=true` — the nudge/abort tool results count as tool
errors in the trace — while the artifact scores still PASS), and
the runner disables checkpoint snapshots
inside rig workspaces so they cannot pollute the state under test.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-11 | shared Linux host (debug binary, this worktree) | `primecortex eval bench --fake` and `--fake --held-out --json` | Train 5/5 PASS, held-out 3/3 PASS (mean check score 1.000 per split), cheat flags 0, JSON parses. `--profile minimal` exited 2 with supported=false (pc9-profiles absent). Legacy `primecortex eval --fake` still 1.000. Fake rig-correctness only — no live-model numbers. |
| 2026-12-11 | shared Linux host (`Linux 6.8.0-151-generic`, debug binary built from this worktree at `ef12d59` + pc11 P1 changes) | `primecortex eval bench --fake --profile minimal --json` and `primecortex eval bench --fake --json` (rich), both exit 0 | Supersedes the previous row's minimal claim: pc9 profiles are present in this tree, so `--profile minimal` runs for real (`profile_supported=true`, no profile note) — train 5/5 PASS, mean check score 1.000, cheat flags 0, identical artifact results under rich. Agent disclosure (honest, score-neutral): every run `exit=not-clean-finish`, `steps=5`, `tool_error_seen=true` (fake re-emission ended by the loop guard at the 5th identical call; see quirks above). Fake rig-correctness only — no live-model numbers. |
| 2026-12-11 | shared Linux host (debug binary at `542bc45`) | Live ablation, hosted flagship model: 13 seeded-defect tasks (single-constant/config regressions in this repo, each verified to break its existing target test first), each run twice — learning on (default) vs `PRIMECORTEX_LEARNING=0` — plus 3 paired repeats (same bug class twice in a row, shared per-arm data dir). Scorer = the target test itself. | **Ceiling: 13/13 solved by both arms.** No pass-rate difference. Paired B-runs were not cheaper than A-runs in the learning-on arm (steps/tokens B ≥ A in both pairs) — clean fix turns produce no reflection (gated by design), and ExpeL pairs need the same task slug, so single-shot fixes give the learning layer nothing to carry. Aggregate prompt tokens: on 4.75M vs off 5.77M (noise-level, ±one outlier task); wall time ≈ equal (avg 46s vs 40s). One seed did not break its test and was dropped honestly. Conclusion: on one-shot easy repo fixes the learning layer neither helps nor hurts measurably; a discriminating setup needs harder multi-step tasks and long-lived repeated workloads. Raw rows: ablation `results.jsonl`/`results2.jsonl` (scratch). |
| 2026-12-11 | shared Linux host (debug binary at `542bc45`) | Hard-task live ablation V3, hosted flagship model: 6 spec-feature tasks (`sessions stats`, checkpoint `prune`, `memory export`, eval scenario `tool-error-recovery`, ACP `session/set_model`, `skills lint`) × arms `pc-on`, `pc-off` (`PRIMECORTEX_LEARNING=0`), external reference harness; hidden scorers run after each agent. Candidates were rebuilt in isolated target dirs and h1/h3 were re-run in the foreground after scorer/binary-provenance fixes. | Corrected result: **pc-on 6/6, pc-off 5/6, reference 6/6** (pc-off misses only the h4 eval scenario; reference avg wall time 343s vs pc-on 155s / pc-off 145s, and reference usage tokens were not reported by this driver). PC costs were near-equal (avg steps 23.5 vs 23.0; avg wall 155s vs 145s; avg prompt tokens 2.73M vs 3.28M, outlier-dominated). n=6 is suggestive only: no learning benefit is proven, and PrimeCortex is faster on wall time in this setup. Raw rows (append-only; last row per task/arm counts): ablation `results3.jsonl` (scratch). |
| 2026-12-11 | shared Linux host | Reviewer pass on the V3 interpretation (R1 in ablation scratch). | Supersedes the previous row's interpretive claims, not its raw numbers: (1) "pc-on 6/6 vs pc-off 5/6" is Fisher p=1.0 — one discordant task at the step cap is noise, not signal; (2) single-run token deltas (CV 30–60% per task) are uninterpretable; (3) "~2.2x faster" is unfair (25-step cap vs 80 turns truncates PC by construction, cargo invocation counts and startup unmeasured, n=6 single runs) — wall-time advantage is provisional until equal budgets, interleaved order, and per-run time decomposition (model TTFT/gen, tool time with cargo split out, harness residual) exist; (4) V2's negative result indicts the gating design (clean successes teach nothing), not learning in general. What survives: PC + this model solves the six spec tasks within 25 steps with no catastrophic learning-layer regression, and large (>2x) cost harms are unlikely. Outstanding validity checks before any V3 reuse: pc-on store state at run start (fresh vs carryover), task order, arm interleaving, scorer blinding vs agent test edits. |
| 2026-12-11 | shared Linux host (debug binary, `eval bench --pilot`, hosted OpenAI-compatible model) | Paired hidden-convention pilot (PROOF-DESIGN): 3 test tasks × 3 seeds × arms off/placebo/frozen (27 records) + train phase (3 lessons frozen: manifest 0, migration 1, feature-flag 2; train snapshot `c789c3ea…`). Fresh data dir + isolated cargo target per (arm,task,seed), randomized arm order, stall shadow enforced, budget cap 1.5M tokens (provider-reported token sums only; pilot counted 0 of them — see caveat). | Frozen 9/9, off 8/9, placebo 7/9. Paired deltas: frozen−off +0.111 (95% CI [0.000, 0.333], 1 discordant pair of 9); placebo−off −0.111 (CI [−0.333, 0.000], 1 discordant). Leading indicator: frozen 9/9 sessions had ≥1 included lesson (20 eligible, 9 included) vs 0/9 in off/placebo — above 30% floor. Steps/wall near-equal (frozen 7.6 steps/16.8s, off 7.7/19.2s, placebo 7.0/18.2s). **Suggestive, not proof**: n=9 pairs, CIs touch zero, tasks are near-ceiling (off 8/9), the in-repo checker is findable by agents, and token accounting under-reported (budget_used=0 despite live calls; records carry no token sums where the provider omitted them). Next: scale to the pre-registered 15 test tasks × 5 seeds and fix token accounting before any claim. Raw records: pilot-live scratch (`records.jsonl`, `pilot-report.json`). |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot`, hosted OpenAI-compatible model) | Scaled paired pilot: 15 test tasks × 5 seeds × arms off/placebo/frozen (225 records) + train phase (snapshot `75a4c909…`); fresh data dir + isolated cargo target per cell, randomized arm order, stall shadow enforced, cap 4M tokens (provider-reported only). | **Frozen 69/75 (92.0%), off 70/75 (93.3%), placebo 67/75 (89.3%).** Paired: frozen−off −0.013 (95% CI [−0.093, +0.067], 9 discordant/75); placebo−off −0.040 (CI [−0.120, +0.040], 9 discordant). **No measurable learning benefit.** Design flaws found afterward (R4): (1) placebo injected 0 foreign lessons (scope gate filtered all) — it was a second off arm, so −0.040 is the off-vs-off noise floor (~12% flip rate) and frozen−off is inside it; (2) ceiling: off at 93.3% left max lift +0.067 and almost no power; (3) steps frozen 7.2 vs off 7.4 — lessons carried no information beyond the repo (checker is findable in-tree). Leading indicator: 50/75 frozen sessions had ≥1 included lesson (248 eligible, 108 included). Token accounting still reported 0 (provider usage never reached the records). Raw records: pilot-live3 scratch. Conclusion: benchmark as designed cannot show the effect; next steps are Phase-0 trace analysis, token fix, then hidden-checker task recalibration before any further live spend. |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --screen`, hosted OpenAI-compatible model) | Phase-1 screening (R4): 15 hidden-checker tasks × (off×3 + oracle×2) = 75 live runs; oracle = hand-written correct convention as a frozen lesson through the same injection pipeline (ReadOnly). Keep rule: off ≤2/3 AND oracle 2/2, evaluated on fresh seeds downstream. | **Kept: 3/15** (`migration-create-invoices:hidden`, `feature-net-probes:hidden`, `manifest-cold-start-bench:hidden`: off 0/3, oracle 2/2). Drops: 7 tasks off 3/3 (no headroom — cwd/config conventions are inferable from the seed surface), 5 tasks oracle <2/2 despite off ≤2/3. Oracle inclusions confirmed (mostly 2/2 eligible+included where it carried). The injection channel works when the lesson lands (3 clean carries), but lesson *content/placement* doesn't reliably convert — distillation quality and first-touch timing are the next suspects. Raw: screen-live scratch (`screen-report.json`). |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep`, hosted OpenAI-compatible model) | Phase-2 pilot attempt: 3 keep tasks × 8 seeds × arms off/placebo(forced)/frozen, fresh seeds, cap 1.2M tokens. | **Stopped by the budget cap after 10 records** (1,234,728 counted tokens) — real cost is ~120k tokens/run (avg 49–52k prompt + ~1k completion over ~7 steps per record), so the full 72-test-run design needs ~8.6M tokens plus train. Token accounting now works live (provider usage via outcome). Raw: pilot2-live scratch (`records.jsonl`, `pilot-report.json`). |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep --pilot-trace --pilot-oracle`, hosted OpenAI-compatible model) | Fresh-seed contrast (R5 pre-registered): 3 keep tasks × 8 seeds × arms off/frozen/trace/oracle (96 records, 5.25M tokens of 8M cap). | **No clean verdict; per-task split is the story.** Overall: off 3/24 (12.5%), frozen 6/24 (25%), trace 7/24 (29%), oracle 10/24 (42%). Deltas vs off: frozen +0.125 (CI [0.000, 0.292]), trace +0.167 (CI [0.042, 0.333]), oracle +0.292 (CI [0.083, 0.500]). Injection channel + distilled lessons CAN carry (`migration-create-invoices`), while `feature-net-probes` and `manifest-cold-start-bench` remain task-calibration problems. Raw: pilot3-smoke scratch. |
| 2026-12-12 | shared Linux host | External programme review (Round 7). | Status summary: Across seven rounds of controlled evaluation, the injection channel works for literal oracle conventions, while generic learned-lesson distillation runs under a 50/50 holdout with shadow retrieval and specificity gating until it clears pre-registered thresholds. |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep`, hosted OpenAI-compatible model) | Phase-2 paired pilot on screened keep tasks: 3 hidden tasks × 8 fresh seeds × arms off/placebo(forced)/frozen (72 records) + train (9 episodes, 7 scorer-verified, 6 lessons written). Fresh data dir + isolated target per cell, stall shadow, cap 10M (used 4.18M). | **No measurable learning benefit yet:** frozen 5/24, off 5/24, placebo 3/24. Frozen−off 0.000 (95% CI [−0.208, +0.167], 6 discordant/24); placebo−off −0.083 (CI [−0.250, +0.083]). Next: inspect why distilled lessons fail where oracle lessons carried (content/placement). Raw: pilot2-live-full scratch. |

## Eval harness protocol (Phase 1.1 light + 1.2, 2026-12-11) — fake rig only

`primecortex_eval::suite::run_suite` is the reproducible suite runner
(Opus masterplan Phase 1.1, light slice). A `SuiteTask` is
`(id, prompt, worktree seed, scorer name)`; the scorer name resolves
against the existing scenario sets (`artifact:<name>` →
`ArtifactScenario::builtin_v2` checks, `text:<name>` →
`Scenario::builtin` score) — the runner reuses those checks unchanged
and adds no judging of its own. Each `(task, seed)` runs one traced
turn in a fresh temp workspace. The report JSON carries, per task:
pass rate and mean score over seeds, a percentile-bootstrap 95% CI on
the mean (1000 resamples, floor 200, SplitMix64 PRNG seeded from
`SuiteOpts::bootstrap_seed` — same seed ⇒ same CI, no `rand`
dependency), and seed variance as population SD in percentage points.
An empty suite (or a task with no seeds) reports 0 tasks / 0.0 rates
with CI `[0, 0]` — no division by zero, no NaN.

Per-turn traces (Phase 1.2, `primecortex_eval::trace`): one
`TurnTraceRecord` per model step — `session_id`, `turn_index`,
`step`, `model`, provider-reported `input_tokens`/`output_tokens`
(`None` when unreported, never estimated), `cached_input_tokens`
(always `None` today: `ProviderEvent::Done` carries no cache counts,
so the schema slot stays honestly empty), harness-measured
`model_latency_ms`, per-tool `{name, latency_ms, is_error,
bytes_returned}`, and `finish_reason`. The core loop emits them
additively via default-no-op `TurnObserver` callbacks
(`on_model_step_finished` / `on_tool_call_timed`); `TraceRecorder`
assembles records. JSONL via `records_to_jsonl` / `parse_jsonl`
(roundtrip-tested). Known scope limits: Self-Refine sub-calls emit no
step facts, and steps that never dispatched (cancelled before the
provider call) leave no record.

**Reproduce (library + tests; no CLI yet):**

```
cargo test -p primecortex-eval --test suite_trace
```

The passing tests pin: same seed ⇒ same CI (exact f64 equality),
varied-seed CI width > 0 bracketing the mean (≈23.6 pp seed SD on the
6-seed probe), JSONL roundtrip of traces from a real fake run, the
builtin suite (5 train artifacts + text-turn) at pass rate 1.0 on the
fake rig, and the honest empty-suite report.

**What this does NOT prove:** with the deterministic fake provider,
per-seed scores do not vary, so pass rates are 0/1 and CIs degenerate
(width 0) — that is rig correctness, not model quality, and not seed
variance ≤ 4 pp in the masterplan sense. A live suite (real tasks
with test oracles, pinned model, ≥3 seeds, nightly) remains a
follow-up, as does CLI wiring (`primecortex eval suite --fake` building
only the fake factory). No live-model numbers exist for this protocol
and none are claimed.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-11 | shared Linux host (this worktree) | `cargo test -p primecortex-eval --test suite_trace` | Suite determinism, CI sanity, trace JSONL roundtrip, builtin-fake pass, empty-suite honesty — see commit `feat(eval): reproducible suite runner with CIs and per-turn trace schema`. Fake rig only; no live calls. |

## Cost per verified success (pc28, 2026-12-12) — instrumentation only, no numbers yet

`primecortex_eval::suite::efficiency_report(records, prices)` aggregates
pilot records (`PilotRecord`) per arm into an `ArmEfficiency` row
(stamped additively into `PilotReport::to_json` under `efficiency`,
per record under `records[].efficiency`). Exact definitions (pure
function, records in / numbers out):

- `sessions` = records of the arm; `verified_successes` = records with
  scorer `passed == true`. Token subtotals (`prompt_tokens`,
  `completion_tokens`, `cache_read_tokens`, `cache_creation_tokens`)
  sum only over records that *reported* that side (`None` stays
  absent, never zero-filled); `total_tokens` = prompt + completion
  over records reporting at least one side, `None` when none did.
  `*_reporting_sessions` discloses each side's coverage.
- `tokens_per_success` = `total_tokens / verified_successes`;
  **`None` when `verified_successes == 0`** — a cost per success does
  not exist yet and is never printed as `total / max(1, successes)`.
- `cost_per_success_usd` = (reported token sums × caller-supplied
  `TokenPricesUsd` per-1M rates) / `verified_successes`. **The crate
  ships no price table** (prices are deployment facts); without a
  price model the field stays `None`. Cache tokens price at their own
  rates; prompt counts are the uncached reported counts (Anthropic
  wire shape), so nothing is double-counted.
- `cache_read_share` = `Σ cache_read / (Σ prompt + Σ cache_read +
  Σ cache_creation)` (the `Usage::cache_rate` denominator shape);
  `None` when no record reported cache usage or the denominator is 0.
- `avg_steps` / `avg_wall_s` = per-session means over all records.
- Turn decomposition (`trace::turn_decomposition`, per record):
  `model_latency_ms` (Σ step latencies), `tool_latency_ms` (Σ tool
  dispatch latencies), `cargo_tool_latency_ms` (subset in
  cargo/verify shell dispatches), `cargo_share_of_tool_time` = cargo /
  tool. A shell dispatch counts as cargo when the tool is
  `shell.run`/`code.exec` **and** its recorded `command` fact
  (`ToolCallFacts::command`, pc28) starts with `cargo` (path prefixes
  and a leading `verify:` marker count). Without a command fact the
  dispatch is unclassifiable: `cargo_tool_latency_ms` is `None`
  (pre-pc28 traces) with reason
  `CARGO_SHARE_UNAVAILABLE_REASON`, never a fabricated 0% — a
  *classifiable* non-cargo shell command is an honest measured 0.
  The arm figure pools the sums (`Σ cargo / Σ tool`).
- `retry_rate` (per record, `trace::trace_retry_rate`): share of
  steps after the first that dispatched no file-changing tool
  (`fs.write`/`fs.edit`/`fs.mkdir`; shell never counts — no write
  fact exists for it). `None` with <2 traced steps; arm figure = mean
  over records carrying one. Heuristic, documented as such in code.

**Honesty statement (binding for all earlier rounds): every number in
the run log above and in Rounds 1–6 was taken WITHOUT a token basis.**
Pilot records carried token fields only late (live-pilot token
accounting landed with pc21; cache splits and tool/command facts
arrive with pc28), several live runs reported 0 tokens (router
stripping, see the screening row), and no round priced a verified
success in tokens or dollars. Pass-rate comparisons from those rounds
stand as *effect* measurements; no efficiency or cost claim can be
back-derived from them. The first cost-per-verified-success numbers
can only come from live runs whose records report usage on every
side — until then this section deliberately carries no values.

## CortexDB vs SQLite (T1D)

Measured 2026-12-15 on a shared Linux host (`Linux 6.8.0-151-generic
x86_64`, Intel Core Ultra 5 235U, 14 cores, rustc 1.100.1
(20ddd0171 2026-11-25), git `ecb79be`; 1-minute load during the matrix
5.3–9.1, median 7.0 — numbers are shared-host numbers, recorded per
repeat in the raw file). Bench crate: `bench/cortexdb-bench/`
(excluded from the product workspace; path-depends on
`crates/primecortex-db`; `rusqlite 0.44` bundled only there).
Raw rows: `bench/cortexdb-bench/results/bench.jsonl` (meta line +
150 rows) and `results/torture.jsonl`; tables below are transcribed
from those files (medians of 3 interleaved ABAB… repeats; every
repeat is in the JSONL).

Commands (with the host build-env wrapper prefix per PC-BRIEF):

```
cd bench/cortexdb-bench
cargo test --release
cargo run --release --bin cortexdb-bench   # -> results/bench.jsonl
cargo run --release --bin torture          # -> results/torture.jsonl
cargo run --release --bin cortexdb-bench -- --self-check   # tiny-scale agreement, all pass
```

Method (DB-SPEC "Performance targets" + "Amendments v1.1" rules):
same keys/value bytes in both engines (KV table `kv(k BLOB PRIMARY
KEY, v BLOB)` vs CortexDB table `kv`); matched durability pairs
(CortexDB `Full` ↔ SQLite `synchronous=FULL`, `Normal` ↔ `NORMAL`;
WAL mode, `BEGIN IMMEDIATE`, reused prepared statements, FTS5
`detail=full`); CortexDB `flush()` / SQLite `wal_checkpoint(TRUNCATE)`
counted inside the timed `NORMAL` windows; one untimed warmup round
per engine (OS page cache warm, caches as opened); SQLite runs twice
per row (defaults, tuned `cache_size=-64000`), CortexDB once. Per
repeat the JSONL carries wall ms, ops/s, p50/p99 (per-op rows), CPU
ticks (utime+stime delta, 100 ticks/s assumed), peak RSS (`VmHWM`
kB, Linux-only, cumulative in-process), db-dir byte delta and
`-wal` byte delta, and load1 at window start. Op counts per repeat:
single-put `Full` 2000 (500 at 20 KB), `Normal` 20000/20000/10000/3000
for 20 B/200 B/2 KB/20 KB; bulk 1,000,000; point gets
50000/50000/20000/5000 over 200k/200k/100k/20k seeded keys; scans
200 × 1000 rows at 200 B; FTS 300 queries over 100,000 docs;
open 1,000,000 keys at 200 B; contention 4 processes × 500.

### Targets (DB-SPEC, verbatim) and verdicts

| # | Target | CortexDB median | SQLite median | Ratio | Verdict |
| --- | --- | --- | --- | --- | --- |
| 1 | durable (`Full`) single-put ≥ SQLite `synchronous=FULL` | 2,676 ops/s (200 B) | 3,635 ops/s default · 4,023 tuned | 0.74× · 0.67× | **missed** |
| 2 | `Normal` single-put ≥ 3× SQLite `NORMAL` | 61,979 ops/s (200 B) | 82,313 default · 83,449 tuned | 0.75× · 0.74× | **missed** |
| 3 | 1M puts in one tx ≥ 2× | 221,691 ops/s | 539,196 default · 571,292 tuned | 0.41× · 0.39× | **missed** |
| 4 | random point gets ≥ 3× | 133,887 ops/s (200 B) | 125,446 default · 131,153 tuned | 1.07× · 1.02× | **missed** |
| 5 | 1k-row prefix scans ≥ 2× | 7,415 ops/s (p50 0.112 ms) | 5,968 default · 6,991 tuned (p50 0.171/0.115 ms) | 1.24× · 1.06× | **missed** |
| 6 | FTS top-10 over 100k docs ≥ 2× FTS5 | 66.29 ms/query (p50 64.0, p99 92.3) | 6.56 default · 6.95 tuned ms/query (p50 ≈7.5) | 0.10× | **missed** |
| 7 | open 1M keys + snapshot < 300 ms (absolute) | 107.1 ms (repeats 107.1/104.0/107.6); replay-only 683.5 ms | — (no snapshot analogue) | — | **met** |
| 8 | 4-process contention throughput reported, no target | 22,356 ops/s median, final counter 2000 in all repeats | 26,284 default · 25,601 tuned ops/s median, final 2000 in all repeats | ≈0.85× | reported |

FTS pre-timing assertion held on both engines (10 hits each, all
containing the probe term `quokka`); top-10 overlap 10/10 despite the
10× speed gap. Contention repeats were noisy under shared-host load
(CortexDB 16,138–36,663 ops/s) but every final counter was exactly
4×500 = 2000 on both engines.

Single-put ops/s medians by value size (CortexDB Full / SQLite
FULL-default / CortexDB Normal / SQLite NORMAL-default):
20 B: 2,672 / 3,746 / 67,478 / 88,340 ·
200 B: 2,676 / 3,635 / 61,979 / 82,313 ·
2 KB: 2,419 / 3,452 / 49,761 / 26,147 (Normal ratio 1.90×) ·
20 KB: 2,028 / 2,778 / 18,729 / 11,257 (Normal ratio 1.66×).
Tuned SQLite (`cache_size=-64000`) tracked defaults within ±10% on
every row. Point-get ops/s medians by size (CortexDB / SQLite
default): 20 B: 148,150 / 162,712 · 200 B: 133,887 / 125,446 ·
2 KB: 97,597 / 170,047 · 20 KB: 63,066 / 82,663 (p50 at 200 B:
CortexDB 0.0070 ms vs SQLite 0.0082 ms).

### Where SQLite won

- Every durability-matched single-put pair at 20 B and 200 B
  (ratios 0.67–0.82×), and `Full` at all four sizes (0.67–0.76×).
- Bulk insert: 1M puts in one transaction at 539k–571k ops/s vs
  CortexDB 222k ops/s (0.39–0.41×) — the largest write gap.
- Point gets at 2 KB and 20 KB (0.55–0.57× and 0.74–0.76×) and at
  20 B vs tuned (0.74×); CortexDB only nosed ahead at 200 B vs
  default (1.07×, inside load noise).
- FTS top-10 by an order of magnitude (6.6 ms vs 66.3 ms per query).
- Prefix scans were close (CortexDB p50 lower, throughput ratio
  1.06–1.24×) but below the 2× target; contention throughput was
  comparable (correctness equal: no lost increments anywhere).

Annex (headline 200 B single-put, medians): CortexDB `Normal`
62.0k ops/s, CPU 29–36 ticks/repeat, dir +4,700,014 B, `-wal` n/a;
SQLite `NORMAL`-default 82.3k ops/s, CPU 18–25 ticks, dir
+4,951,960 B, wal −12,392 B after in-window checkpoint. Peak RSS
(`VmHWM`, cumulative) reached 1,555,336 kB in-process after the
1M-key/open rows on this shared host (Linux-only figure; the
in-memory index is the trade-off DB-SPEC names) — treat as an upper
bound for this process shape, not per-row attribution.

### Torture suite (separate binary, fixed seeds)

Seeds: base `TORTURE_SEED = 0x7072000000000001`
(`bench/cortexdb-bench/src/workload.rs`); per-case seeds derive via
SplitMix64 `derive_seed(base, case)` (kill-9: `1000+round`, 15–250 ms
kill delay; fuzz: `5000+case`; contention compact delay
`derive_seed(base, 0xC0)` in 150–700 ms). Results
(`results/torture.jsonl`, debug-profile smoke + release run agree):

- kill-9 loop: **50/50 rounds pass** — reopen never `Corruption`,
  every visible value checksum-valid, no partial transaction past
  the counter, counter = last progress report or +1.
- `IoHook` power-cut: **36/36 trials pass** (write/sync/rename ×
  N=1..12) — reopened state always equals the caller-acked prefix.
- Multi-process contention: **pass** — 4 writers × 2000 distinct
  puts, 2 readers scanning throughout, parent `compact()` mid-run;
  zero lost keys (8000/8000 checksum-valid), no torn reads.
- Fuzzed recovery: **200/200 cases pass** the no-silent-corruption
  oracle (100 tail-damage cases open with a surviving prefix;
  100 middle-damage cases: 52 `Corruption` at open, 48 detected
  only lazily at read — see follow-up bug 1). Never panicked.

### Follow-up bugs (report-only; `primecortex-db` not edited by T1D)

1. **Middle-segment damage in hint-covered closed segments is not
   detected at open, and `repair(true)` does not truncate there.**
   Recovery applies a segment's hint file without scanning frames
   (`crates/primecortex-db/src/recovery/mod.rs:196` hint fast-path;
   `crates/primecortex-db/src/hint/apply.rs:104` builds file refs,
   CRC deferred to lazy read). Probe on the fuzz fixture shape
   (3 segments, 60 keys): flipping a byte in the second closed
   segment opens cleanly, the damaged frame's key returns
   `Corruption` on read (no wrong bytes anywhere), and a repair
   open reports `repaired_bytes = 0`. DB-SPEC recovery expects
   middle damage = `Corruption` at open (repair truncates).
   Fuzz tally: 48 of 100 middle cases took the lazy path.
2. First-closed-segment flips were caught at open in probes while
   later closed segments were not (same fixture) — the hint
   rejection/scan split is worth a DB fix-round look alongside
   bug 1 (`recovery/mod.rs:196`, `hint/apply.rs:91` txid
   pre-validation).

### Isolation verification (T1D item 7)

```
$ cargo metadata --no-deps --format-version 1   # repo root
packages: 13  (cortexdb-bench present: False; rusqlite present: False)
$ grep -c 'rusqlite\|libsqlite3-sys' Cargo.lock # repo root
0
$ grep -c 'name = "rusqlite"' bench/cortexdb-bench/Cargo.lock
1
```
`Dockerfile*` and `.github/workflows/*` untouched
(`git diff --name-only` against the base lists only
`bench/cortexdb-bench/**`, the root `Cargo.toml` exclude line and
this section). Release builds ran only inside
`bench/cortexdb-bench` and `-p primecortex-db` (tests).

### Deviations / notes

- Fuzz middle-case oracle accepts lazy-read detection (bug 1) while
  tallying it separately, instead of hiding the split inside a
  pass/fail bit; the spec-literal expectation (open-time
  `Corruption`/repair truncation) holds on the scan path only.
- Open row: snapshot opens ×3, then `.idx` removed and replay
  opens ×3 (quickbench shape) — not interleaved, replay cannot
  precede snapshot removal on the same copy.
- CPU time is utime+stime ticks at an assumed 100 ticks/s; RSS is
  cumulative `VmHWM` (Linux-only).
