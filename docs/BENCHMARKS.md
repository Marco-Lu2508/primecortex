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

### Harness bench rows: profile, tools, git source (T28)

`primecortex bench harness` accepts `--profile rich|smart|minimal|bash-only|plan`
(default: **smart**, the CLI default — a default bench now
measures what `primecortex run` users get; `--profile rich`
reproduces the previous all-schemas-upfront setup). Every row's
`note` stamps three honesty fragments:

- `profile=<name>` — the harness profile the turn actually ran
  under (e.g. `profile=smart`);
- `tools=<a,b,…>` — the bounded executed-tool sequence for the
  turn (at most 20 names, then `+N`; `tools=none` when nothing
  executed), so a step gap can be explained from the row alone;
- `git_src=build|cwd-head|unknown` — where the row's `git_sha`
  came from: the build-time stamp (`build.rs` records `HEAD` at
  compile time), falling back to the cwd checkout's `HEAD` only
  when the build had no git (`cwd-head`), else `unknown`.

Example note: `approval=auto; profile=smart; tools=tool_search,browser.open,fs.write; git_src=build`.

### Task bank v3 + learning-effect track (T30)

Bank v2 could not separate the harnesses (36/36 everywhere in
`BENCH-W5-v2`), so v3 keeps the 12 v2 tasks as a regression subset
and adds 25 harder ones (37 total: 6 artifact, 13 browser, 11 shell,
7 code):

- **Browser (6 new):** multi-page archive lookup, form fill + POST
  whose per-seed confirmation code must land in a file, ≥1.5 s
  delayed content, a consent overlay that must be dismissed, an
  iframe note, and a table peak-find. Sites are served by one shared
  fixture server (`primecortex bench serve-fixtures --bank DIR
  --task ID`) used identically by the in-process runner and the
  Hermes arm: static `site/` files plus declarative `routes.toml`
  POST handlers and per-path delays. Confirmation codes derive
  deterministically from the run seed (`BNCH…`, see
  `harness_bench::routes::confirmation_code`).
- **Code (3):** small stdlib-only Python projects scored by
  `python3 -m unittest` via `command_exit0`. Tests are tamper-proof:
  the runner restores each task's bank-side `pristine/` tree over
  the workspace after the turn, before checks run.
- **Recovery (2):** the obvious first action fails (a tool whose
  required `--out` flag is named only in its error; a stale input
  path that does not exist). **Multi-step (2):** 5–8 dependent
  operations (filter → aggregate → sort → report; extract → count).

No answer may appear in any prompt anymore: the loader rejects a
bank where a `file_contains` needle (case/whitespace-normalized,
digit-grouping aware) shows up in the prompt, for every kind —
per-check `allow_in_prompt = true` exempts instructional literals
only. The v2 shell prompts that stated their answers were rewritten.

**Learning-effect track** (`bench harness --learning`): three task
families (`ci-test-command`, `archive-shop`, `json-flag-cli`) with
≥4 instances each share one hidden structure with different answers
per instance. The **persist** arm runs a family's instances as
separate sessions on one shared data dir (lessons/reflections carry
over); the **fresh** arm gives each instance a new data dir. Rows
carry `arm=persist|fresh` plus `family=`/`instance=`/`lessons+<n>`
note stamps. The per-family summary reports steps/tokens/pass for
instance 1 vs instances 2..N per arm; the **learning effect** is the
persist arm's step/token change on instances 2..N relative to the
fresh arm (negative % = persist cheaper). Offline, the track is
plumbing-verified with scripted providers (a lesson written after
instance 1 is injected into instance 2's request under persist and
absent under fresh); live numbers need the orchestrator's live
passes — none are claimed here.

**Counting correction (T32):** the `lessons+<n>` stamps in the
2026-12-15/16 live passes (`fcb3610`, `16218c7`) were a counting
bug, not evidence: the counter stat'ed `<data_dir>/memory.db`
(which never exists — the store lives at `memory.db.cdb`) and
counted only the global scope, so it reported `lessons+0` even
had lessons been written. Those passes' persist-vs-fresh step
deltas (−8.9 % at p = 0.26; the `16218c7` passes) are therefore
noise-level readings of a track whose write path also never
fired for these task types (no verification evidence → no
reflection → no lesson). Treat all pre-T32 learning-track deltas
as unmeasured. The counter now reads the `.cdb` stores, counts
lessons in all scopes, and stamps
`lessons+<n>; reflections+<n>; playbook+<n>` deltas per row.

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

**Status (2026-12-15, T18): the live rows above bleiben
nicht gemessen.** No foreign-harness numbers exist yet, and no
PrimeCortex live-bank numbers exist yet. Filling the live rows is
T18's guarded command (PrimeCortex arm) plus the orchestrator's
manual Hermes arm (`docs/BENCHMARK-HERMES-ARM.md`); until then no
cross-harness claim is made here. The PrimeCortex **fake** row
below is measured (offline contract only — not model quality).

#### T18 neutral bank — PrimeCortex fake row (offline contract)

Command (2026-12-15, this worktree, debug binary):
`primecortex bench harness --bank bench/taskbank --out <dir>`
(default mode = deterministic fake provider, `arm=fake`).
Bank: `neutral-v1`, 12 tasks (6 artifact / 3 browser / 3 shell).
Bank version 2 (T25): the `multi-file-output` check for
`out/b.txt` is now `text = "B"` (the prompt never asks for a
trailing newline); v1 rows are not comparable for
multi-file-output.
The text-only fake makes no tool calls, so artifact scores come
only from checks the seed already satisfies; browser rows are
honestly `passed=false` with an unsupported note (no
`PRIMECORTEX_CHROMIUM` configured in the run env). This row
proves the runner/schema/report path end-to-end offline; it is
**not** model quality and must never be merged into live rows.

| Harness | Arm | Tasks solved | Pass rate | Mean score | Tokens / task | Wall / task | Cost / task | Status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| primecortex | fake | 0/12 | 0.0% | 0.090 | 2 (9/12 reported) | 7 ms | — (0/12) | offline contract (fake provider) — not model quality |
| Hermes | live | — | — | — | — | — | — | nicht gemessen — orchestrator arm pending (see docs/BENCHMARK-HERMES-ARM.md) |

Guarded live mode was exercised only far enough to prove the
refusal (never acknowledged, no model call):
`primecortex bench harness --bank bench/taskbank --live --model meta/muse-ember-1.1 --runs 1`
printed the estimate (`12 tasks x 1 arms x 1 repeats x 60000 est.
tokens = 720000 tokens`, price table $0.00/1M for this model,
estimate $0.00, no budget cap set) and exited 2 with
"nothing was run".

## Run log

Append one row per real measurement. Never edit a number in place;
add a new row instead.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-09 | — | — | Template created; all values above honestly "nicht gemessen". First real rows land with the Phase-3 eval report. |
| 2026-12-09 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, load ~4.2-4.7, 14 cores) | `cargo build -p primecortex-cli --bin primecortex` (debug profile, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_INCREMENTAL=0`), then a throwaway probe binary calling `primecortex_eval::perf::measure_cold_start` / `measure_cold_start_median(path, 5)` on `primecortex repl` with EOF stdin | Cold start, pass 1: samples 13, 8, 8, 10, 11 ms → **median 9 ms**. Pass 2 (warm page cache, same binary, same minute): 8, 8, 9, 9, 8 ms → median 8 ms. The table above cites pass 1. Debug profile only — **no release-profile number was measured** (release builds are out of scope for this wave); repeat on the reference machine before treating either pass as a budget proof. |
| 2026-12-10 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, load ~6.6–8.1, 14 cores) | `cargo build --release -p primecortex-cli --bin primecortex` (release profile), then a throwaway probe calling `primecortex_eval::perf::measure_cold_start` ×5 + `measure_cold_start_median(path, 5)` on `primecortex repl` with EOF stdin | Release cold start: samples 9, 8, 9, 8, 7 ms → **median 7 ms** (7.076 ms). A second identical probe run in the same minute: 10, 8, 7, 8, 8 ms → median 7 ms (7.354 ms). An independent Python spawn-and-close-stdin timing of the same binary gave median 6.4 ms (pass 1: 15.8, 6.3, 5.9, 6.4, 7.3 ms) and 6.9 ms warm — same order, cited table value is the `measure_cold_start_median` result (7 ms). Binary size: **17 285 984 bytes** (`stat`, ELF, sha256 `eed184b5…cc60de89ec3f08`), unstripped local release build. Host was loaded (load ~8) — repeat on the reference machine before treating this as a budget proof. |
| 2026-12-15 | shared Linux host | `primecortex bench harness --bank bench/taskbank --out <dir>` (debug binary, default fake mode; T18) | Offline contract run over bank `neutral-v1` (12 tasks): fake row 0/12 solved, mean score 0.090, tokens/task 2 (9/12 reported, nominal fake usage), wall/task 7 ms, cost — (0/12 reported). Browser rows `passed=false` with unsupported note (no Chromium configured). Live guard refusal verified separately (estimate printed, exit 2, nothing run). No live model called; no cross-harness claim. |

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
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot`, hosted OpenAI-compatible model) | Scaled paired pilot: 15 test tasks × 5 seeds × arms off/placebo/frozen (225 records) + train phase (snapshot `75a4c909…`); fresh data dir + isolated cargo target per cell, randomized arm order, stall shadow enforced, cap 4M tokens (provider-reported only). | **HISTORICAL (E21): the numbers in this row were recorded under pre-fix token accounting (provider usage counted 0) and superseded interpretation; do not cite them as current evidence.** **Frozen 69/75 (92.0%), off 70/75 (93.3%), placebo 67/75 (89.3%).** Paired: frozen−off −0.013 (95% CI [−0.093, +0.067], 9 discordant/75); placebo−off −0.040 (CI [−0.120, +0.040], 9 discordant). **No measurable learning benefit.** Design flaws found afterward (R4): (1) placebo injected 0 foreign lessons (scope gate filtered all) — it was a second off arm, so −0.040 is the off-vs-off noise floor (~12% flip rate) and frozen−off is inside it; (2) ceiling: off at 93.3% left max lift +0.067 and almost no power; (3) steps frozen 7.2 vs off 7.4 — lessons carried no information beyond the repo (checker is findable in-tree). Leading indicator: 50/75 frozen sessions had ≥1 included lesson (248 eligible, 108 included). Token accounting still reported 0 (provider usage never reached the records). Raw records: pilot-live3 scratch. Conclusion: benchmark as designed cannot show the effect; next steps are Phase-0 trace analysis, token fix, then hidden-checker task recalibration before any further live spend. |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --screen`, hosted OpenAI-compatible model) | Phase-1 screening (R4): 15 hidden-checker tasks × (off×3 + oracle×2) = 75 live runs; oracle = hand-written correct convention as a frozen lesson through the same injection pipeline (ReadOnly). Keep rule: off ≤2/3 AND oracle 2/2, evaluated on fresh seeds downstream. | **Kept: 3/15** (`migration-create-invoices:hidden`, `feature-net-probes:hidden`, `manifest-cold-start-bench:hidden`: off 0/3, oracle 2/2). Drops: 7 tasks off 3/3 (no headroom — cwd/config conventions are inferable from the seed surface), 5 tasks oracle <2/2 despite off ≤2/3. Oracle inclusions confirmed (mostly 2/2 eligible+included where it carried). The injection channel works when the lesson lands (3 clean carries), but lesson *content/placement* doesn't reliably convert — distillation quality and first-touch timing are the next suspects. Raw: screen-live scratch (`screen-report.json`). |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep`, hosted OpenAI-compatible model) | Phase-2 pilot attempt: 3 keep tasks × 8 seeds × arms off/placebo(forced)/frozen, fresh seeds, cap 1.2M tokens. | **Stopped by the budget cap after 10 records** (1,234,728 counted tokens) — real cost is ~120k tokens/run (avg 49–52k prompt + ~1k completion over ~7 steps per record), so the full 72-test-run design needs ~8.6M tokens plus train. Token accounting now works live (provider usage via outcome). Raw: pilot2-live scratch (`records.jsonl`, `pilot-report.json`). |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep --pilot-trace --pilot-oracle`, hosted OpenAI-compatible model) | Fresh-seed contrast (R5 pre-registered): 3 keep tasks × 8 seeds × arms off/frozen/trace/oracle (96 records, 5.25M tokens of 8M cap). | **No clean verdict; per-task split is the story.** Overall: off 3/24 (12.5%), frozen 6/24 (25%), trace 7/24 (29%), oracle 10/24 (42%). Deltas vs off: frozen +0.125 (CI [0.000, 0.292]), trace +0.167 (CI [0.042, 0.333]), oracle +0.292 (CI [0.083, 0.500]). Injection channel + distilled lessons CAN carry (`migration-create-invoices`), while `feature-net-probes` and `manifest-cold-start-bench` remain task-calibration problems. Raw: pilot3-smoke scratch. |
| 2026-12-12 | shared Linux host | External programme review (Round 7). | Status summary: Across seven rounds of controlled evaluation, the injection channel works for literal oracle conventions, while generic learned-lesson distillation runs under a 50/50 holdout with shadow retrieval and specificity gating until it clears pre-registered thresholds. |
| 2026-12-12 | shared Linux host (debug binary, `eval bench --pilot --pilot-keep`, hosted OpenAI-compatible model) | Phase-2 paired pilot on screened keep tasks: 3 hidden tasks × 8 seeds × arms off/placebo(forced)/frozen (72 records) + train (9 episodes, 7 scorer-verified, 6 lessons written). Fresh data dir + isolated target per cell, stall shadow, cap 10M (used 4.18M). | **No measurable learning benefit yet:** frozen 5/24, off 5/24, placebo 3/24. Frozen−off 0.000 (95% CI [−0.208, +0.167], 6 discordant/24); placebo−off −0.083 (CI [−0.250, +0.083]). Next: inspect why distilled lessons fail where oracle lessons carried (content/placement). Raw: pilot2-live-full scratch. |
| 2026-12-15 | shared Linux host (this worktree) | Wave 4 learning v2 gates (fake rig only, no live calls): `cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test -p primecortex-memory -p primecortex-core -p primecortex-eval -p primecortex-cli --no-fail-fast` | Learning v2 mechanisms verified by fake-provider tests only: specificity write gate + quarantine proofs (red on pre-change code), pair distillation, dose 1 / exact-tier 2, dedicated 1,200-char budget, pilot validity gates + McNemar/clustered CI, 10-family bank (55 instances), real verification evidence, reflection dose rules. Test counts only — no model-quality numbers; the powered live proof run is a later orchestrator step (T18 procedure). |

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

## CortexDB vs SQLite (T1D baseline, T1E + T1F re-measured)

T1D measured 2026-12-15 on a shared Linux host (`Linux 6.8.0-151-generic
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

**T1E re-measurement (2026-12-15, same host, same harness/method;
1-minute load 1.97–3.02, median 2.19 — lower than T1D, so absolute
numbers are not comparable across runs; every ratio below is from
interleaved repeats in its own run):** the T1E commits changed
the read path (shared commit sequence, no write lock/syscall on
steady-state reads), the commit path (no per-commit maintenance
lock, cached append handle, batched writes, no encode clones,
maintainer fast path), bulk apply (move semantics, hash overlays,
direct frame encoding), FTS (dense doc arrays, threshold top-k)
and recovery (`Db::verify`, full-scan repair); see the commit log
on `feat/pcx3-dbperf`. Raw rows: `results/bench.jsonl` now holds
the T1E run (150 rows; T1D rows were replaced by the re-run —
round-by-round T1D medians are preserved in the table below) and
`results/torture.jsonl` appends the T1E run after the T1D run.
Profiling: `cargo run --release -p primecortex-db --example
profile` / `profile_micro` (phase breakdowns per commit in the
commit bodies). Per-row subsets without the full matrix:
`cargo run --release --bin cortexdb-bench -- --only
single|bulk|gets|scan|fts|open|contention`.

**T1F re-measurement (2026-12-15, same host/method; 1-minute load
6.95–9.20, median 7.99 — a heavily loaded host, higher than both
earlier runs, so absolute numbers are not comparable across runs;
every ratio below is from interleaved repeats in its own run):**
preallocated segments with positioned writes and `sync_data`
rotation syncs, mmap'd closed segments, batched scan
materialization, the `4 * last snapshot size` snapshot cadence and
the put existence fast path; see the commit log on
`feat/pcx4-dbperf2`. `results/bench.jsonl` now holds the second of
two full T1F matrix runs (load median 7.99; the first, median
8.79, agreed in direction on every row — its headline medians are
quoted per row below where they differ materially), and
`results/torture.jsonl` appends the T1F run after the T1D/T1E runs
with identical tallies (fuzz categories 52 corruption-at-open /
48 lazy / 100 tail). Phase splits: `examples/profile_t1f.rs`
(new; `profile.rs` is at the ~300-line cap) reports per-row phase
costs — Full commit is ~99% sync (`profile_micro`: preallocated
write+`sync_data` 157 µs vs append-grown 314 µs at load ~7.4),
bulk is closure/overlay-dominated (1,419 ns/op at load ~7.7 vs
478 ns/op encode+CRC; exactly one periodic snapshot lands inside
a fresh bulk `db.write`, after apply), gets split first-touch CRC
vs warm passes, scans split count-only iteration (6.6 µs/1k) from
materialization (~99 µs/1k derived).

**Load caveat for T1F ratios:** SQLite `NORMAL` single-put
collapsed host-wide in both T1F matrix runs (interleaved medians
11,465 and 42,106 ops/s at 200 B vs T1E's 67,860 at load ~2.2;
target 2 stayed met by a wide margin either way). The `Full`,
bulk, get and scan ratios are interleaved within-run and are the
honest T1F verdicts, but their absolute levels carry more host
noise than T1D/T1E; a quiet-host rerun can only move them.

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

### Targets (DB-SPEC, verbatim) and verdicts (T1D → T1E → T1F)

| # | Target | T1D (ratio) | T1E (ratio) | T1F (ratio) | Verdict |
| --- | --- | --- | --- | --- | --- |
| 1 | durable (`Full`) single-put ≥ SQLite `synchronous=FULL` | 2,676 / 3,635 (0.74×) | 3,125 / 3,952 (**0.79×**) | 4,064 / 3,581 (**1.13×**; run 1: 2,306 / 1,521 = 1.52×) | **met** (T1F, both runs, load ~8) |
| 2 | `Normal` single-put ≥ 3× SQLite `NORMAL` | 61,979 / 82,313 (0.75×) | 328,637 / 67,860 (**4.84×**) | 203,755 / 42,106 (**4.84×**; SQLite side load-collapsed, see caveat) | **met** |
| 3 | 1M puts in one tx ≥ 2× | 221,691 / 539,196 (0.41×) | 274,200 / 783,289 (**0.35×**) | 167,556 / 378,835 (**0.44×**; run 1: 252,601 / 317,157 = 0.80×) | **missed** |
| 4 | random point gets ≥ 3× (200 B) | 133,887 / 125,446 (1.07×) | 479,757 / 252,467 (**1.90×**) | 376,746 / 168,812 (**2.23×**; gets subset run: 268,693 / 89,228 = 3.01×) | **missed** (met at 20 B: 687,408 / 176,336 = 3.90×) |
| 5 | 1k-row prefix scans ≥ 2× | 7,415 / 5,968 (1.24×) | 14,019 / 7,267 (**1.93×**; vs tuned 8,916 = 1.57×) | 4,803 / 5,671 (**0.85×**; vs tuned 6,056 = 0.79×; run 1: 7,751 / 7,672 = 1.01×) | **missed** at load ~8 (was 1.93× at load ~2.2) |
| 6 | FTS top-10 over 100k docs ≥ 2× FTS5 | 66.29 / 6.56 ms/query (0.10×) | 0.82 / 6.33 ms/query (**7.7× faster**) | 1.29 / 9.67 ms/query (**7.5× faster**) | **met** |
| 7 | open 1M keys + snapshot < 300 ms (absolute) | 107.1 ms; replay-only 683.5 ms | 126.2 ms; replay-only 483.8 ms | 175.3 ms; replay-only 722.1 ms (load ~8 inflates both) | **met** |
| 8 | 4-process contention throughput reported, no target | 22,356 / 26,284 ops/s, final 2000 | 59,304 / 39,227 ops/s (ranges overlap), final 2000 in all repeats | 7,162 / 18,965 ops/s at load ~8, final 2000 in all repeats | reported (load-distorted) |

FTS pre-timing assertion held on both engines in both runs (10 hits
each, all containing the probe term `quokka`); top-10 overlap 10/10
in both runs. Contention final counters were exactly 4×500 = 2000 on
both engines in every repeat of both runs.

Single-put ops/s medians by value size, T1F run 2 (CortexDB Full /
SQLite FULL-default / CortexDB Normal / SQLite NORMAL-default;
T1E in the targets table above): 20 B: 6,134 / 3,445 / 226,626 /
12,667 · 200 B: 4,064 / 3,581 / 203,755 / 42,106 · 2 KB: 1,460 /
1,375 / 34,273 / 4,585 · 20 KB: 2,072 / 2,090 / 17,172 / 6,613.
Full ratios by size: 1.78× / 1.13× / 1.06× / 0.99× — the durable
row is at parity-or-win at every size in this run. Point-get
ops/s medians by size, T1F run 2 (CortexDB / SQLite default;
ratios 3.90× / 2.23× / 1.91× / 1.54×): 20 B: 687,408 / 176,336 ·
200 B: 376,746 / 168,812 · 2 KB: 310,758 / 162,798 · 20 KB:
109,822 / 71,390. A dedicated gets subset run at load ~12 measured
3.01× at 200 B, 2.93× at 2 KB and 2.27× at 20 KB — the 3× target
is within host-noise distance at 200 B but not robustly met in the
matrix run. Prefix scans: CortexDB 4,803 ops/s vs SQLite default
5,671 · tuned 6,056 at load ~8 (T1E at load ~2.2 was 14,019 vs
7,267/8,916); the batch path removed per-row lock/`pread`/CRC-path
work, and the residual bound is per-row key/value allocation in
the returned `Vec<(Vec<u8>, Vec<u8>)>` (profile: count-only
iteration 5.8 µs vs scan 126 µs per 1k at load ~8.4 —
allocation-dominated, shared by both engines' shapes).
FTS: CortexDB 1.29 ms/query vs SQLite default 9.67 ms/query.

Annex (headline 200 B single-put): T1F run 2 CortexDB `Normal`
203.8k ops/s (profile example, same code: ~3.6 µs/op at load ~7.5);
SQLite `NORMAL`-default 42.1k ops/s (load-collapsed; T1E measured
67.9k at load ~2.2). Peak RSS (`VmHWM`, cumulative) — see raw
rows; the in-memory index remains the trade-off DB-SPEC names.
Segment files are preallocated at 64 MiB physical size since T1F
(logical lengths in stats are unchanged); `dir_bytes_delta` in the
raw rows therefore reflects preallocation, not log growth.

### Where SQLite won (T1F)

- Bulk insert: 1M puts in one transaction at 379k ops/s (SQLite
  default) vs CortexDB 168k ops/s (0.44×; run 1: 317k vs 253k,
  0.80×) — still the largest write gap. Measured phases
  (`profile_t1f`, 200k scale, load ~7.7–9.8): closure/overlay
  1,419–1,805 ns/op, encode+CRC 280–478 ns/op, write+apply derived
  ~1,857 ns/op, and exactly one periodic snapshot inside a fresh
  bulk `db.write` (removing periodic snapshots measured
  3,278 → 2,727 ns/op at the profile baseline; the 4× cadence
  bounds later snapshots but cannot skip the first on a fresh db).
  Rotation now syncs closed segments with `sync_data` (constant
  preallocated size), removing the per-segment `sync_all` T1E
  named. SQLite pays one WAL checkpoint for the same window.
- The 2× prefix-scan target at load ~8 (0.85× vs default, 0.79× vs
  tuned; T1E at load ~2.2 was 1.93×/1.57×). The batch path
  (T1F item 4) removed per-row readers-lock/`pread`/CRC-path work;
  the residual bound is per-row key/value allocation in the
  returned `Vec<(Vec<u8>, Vec<u8>)>` (profile: count-only 5.8 µs
  vs materialized scan 126 µs per 1k rows), which both engines pay.
- The 3× point-get target at 200 B in the matrix run (2.23×;
  dedicated subset 3.01×, 2 KB 1.91×/2.93×, 20 KB 1.54×/2.27×).
  Closed segments are now mmap-served (no syscall per get, CRC
  over the mapped slice), but the value cache (64 MiB) still does
  not cover the datasets and the copies out of the mapping plus
  per-op harness timing bound the ratio under load.
- Durable single-put (`Full`) at 20 KB only (0.99× in run 2;
  parity-or-win at 20 B/200 B/2 KB). Measured cause unchanged in
  kind: per-commit `sync_data` dominates both engines (~99% of
  CortexDB `Full` cost in the profile); preallocated-segment
  writes measured ~157 µs per write+sync_data vs ~314 µs for
  append-grown files in `profile_micro` (load ~7.4), which closed
  the 200 B gap T1E measured at 0.79×.

### Torture suite (separate binary, fixed seeds)

Seeds: base `TORTURE_SEED = 0x7072000000000001`
(`bench/cortexdb-bench/src/workload.rs`); per-case seeds derive via
SplitMix64 `derive_seed(base, case)` (kill-9: `1000+round`, 15–250 ms
kill delay; fuzz: `5000+case`; contention compact delay
`derive_seed(base, 0xC0)` in 150–700 ms). Results
(`results/torture.jsonl`, T1F run appended after the T1D/T1E runs
with identical deterministic tallies; full suite re-run after the
last code change, load ~7.9; fuzz categories identical: 52
corruption-at-open / 48 lazy / 100 tail):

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
  only lazily at read — the lazy path is unchanged by design for
  fast open, see below). Never panicked.

### Follow-up bugs from T1D — status after T1E

1. **Middle-segment damage in hint-covered closed segments**
   (T1D: opens cleanly, `repair(true)` reported
   `repaired_bytes = 0`). **Fixed for the repair/verify paths:**
   `Db::verify()` frame-scans every segment (hints and snapshots
   ignored, CRC + txid order) and reports the first corruption
   read-only; a repair-mode open ignores hint files, chain-validates
   snapshot-covered segments (discarding the snapshot into a full
   repair replay when broken), truncates at the first bad frame
   and counts the dropped bytes in `repaired_bytes`. Fast
   non-repair open stays lazy by design (documented in
   `recovery/mod.rs`): the damaged frame's key returns
   `Corruption` at read, never wrong bytes. Covered by
   `middle_damage_verify_and_repair` in `tests/recovery.rs`.
2. First-closed-segment hint rejection (equal txids inside the
   two-op first frame fail the hint txid pre-validation in
   `hint/apply.rs`, falling back to a scan): **unchanged** —
   correct (scan fallback) but slower; noted here so the split is
   not mistaken for the damage-detection gap above.

### Isolation verification (T1D item 7, re-checked T1F)

```
$ cargo metadata --no-deps --format-version 1   # repo root
packages: 13  (cortexdb-bench present: False; rusqlite present: False)
$ grep -c 'rusqlite\|libsqlite3-sys' Cargo.lock # repo root
0
$ grep -c 'name = "rusqlite"' bench/cortexdb-bench/Cargo.lock
1
$ grep -c 'name = "memmap2"' Cargo.lock          # root: the one new
1                                                # product dependency (T1E)
```
`cargo deny check` inside `bench/cortexdb-bench`: advisories, bans,
licenses, sources all ok (re-checked T1F; no dependency changes in
T1F — `memmap2` remains the one T1E product dependency). `Dockerfile*` and `.github/workflows/*`
untouched (`git diff --name-only` against the base lists only
`bench/cortexdb-bench/**`, the root `Cargo.toml`/`Cargo.lock`
dependency pin, `crates/primecortex-db/**` and this section).
Release builds ran only inside `bench/cortexdb-bench` and
`-p primecortex-db` (examples/tests).

### Deviations / notes

- Targets 3 (bulk), 4 (point gets at ≥200 B in the matrix run;
  subset run met 3×), 5 (scans at load ~8) stay **missed** with the
  measured causes above; target 1 (Full) is met in both T1F matrix
  runs. No numbers were rounded toward the targets. T1F load
  (median ~8.0) was higher than T1E (2.2) and T1D (7.0); all
  verdicts use within-run interleaved ratios, and absolute
  cross-run deltas are not claimed.
- The T1E note "mmap'd segment reads were not implemented" is
  superseded: T1F maps closed segments (item 3). The verified-frame
  cache + `pread` path remains for the active segment.
- T1F deviations from the spec text (code won): phase splits live
  in a new `examples/profile_t1f.rs` (`profile.rs` is at the
  ~300-line cap; `profile_micro.rs` was extended per spec); the
  bulk snapshot premise (~6 in-window snapshots) did not hold —
  exactly one periodic snapshot lands inside a fresh bulk write,
  so the 4× cadence bounds steady-state snapshots, not the first;
  encode-time op sorting was not done (bench keys insert in
  ascending order already; profile write+apply share was below
  the spec's 10% trigger once closure/encode are accounted);
  catch-up reloads bound their last-segment scan by the published
  COMMITSEQ head (required so reloads racing peer compactions do
  not zero-scan preallocated tails and lap into deleted
  generations; `tests/multiprocess.rs` peer-visibility test green).
- Segment files are 0600 on Unix since T1F (item 5, E19 db side);
  existing files are not chmodded.
- The spec's optional exclusive-writer fast path was **not**
  implemented: every commit generation still takes the exclusive
  `LOCK` file lock. The shared-sequence design needs no
  single-writer assumption (mismatches fall back to full
  catch-up), and `tests/multiprocess.rs` gained
  `second_writer_appearing_mid_run_loses_nothing` +
  `peer_sees_commit_right_after_writer_returns`.
- mmap'd segment reads were **not** implemented (the verified-frame
  cache + `pread` path was kept); the 2 KB/20 KB get ratios
  (1.52×/1.37×) are the accepted remainder.
- FTS prefix search is additive API only
  (`search_text_term_prefix`); no other crate wires it yet, per
  spec (a later task does).
- Open row: snapshot opens ×3, then `.idx` removed and replay
  opens ×3 (quickbench shape) — not interleaved, replay cannot
  precede snapshot removal on the same copy. T1F snapshot-open
  median 175.3 ms at load ~8 (T1E: 126.2 ms at load ~2.2; replay
  722.1 vs 483.8 ms) — within the <300 ms target either way.
- CPU time is utime+stime ticks at an assumed 100 ticks/s; RSS is
  cumulative `VmHWM` (Linux-only).
- Gate note (T1E run): `cargo test -p primecortex-cli --test e2e
  schedule_run_ticker_fires_and_persists_history` fails
  intermittently on this host (SIGINT lost when it lands inside a
  tick's agent-turn work; reproduced 1-in-6 standalone trials,
  ticker code in `primecortex-cli` untouched by T1E — see the
  final report). All other gate items pass.

## CortexDB vs SQLite (T1G)

T1G measured 2026-12-15 on the same shared Linux host
(`Linux 6.8.0-151-generic x86_64`, Intel Core Ultra 5 235U,
14 cores). Method: release binaries of integ `5415cad` (base)
and the T1G branch tip (head), run interleaved A/B per group
via `bench/cortexdb-bench/scripts/ab.sh` (3 outer rounds × the
harness's 3 internal ABAB repeats = **9 samples per arm per
row**; order alternates and rotates). Overall load1 across the
run: min 1.50, median 2.37, max 6.10; per group medians —
single 1.81, bulk 2.08, scan 2.39, gets 2.76, fts 3.37,
open 5.58, contention 6.09. Every ratio below is computed
within its own interleaved window (head-window SQLite arms).
Compact summary: `bench/cortexdb-bench/results/ab-t1g-summary.json`
(per-row `summaries`: row, size, engine, variant, arm → n,
median/min/max ms/op, load1 range). Raw per-sample JSONL is
not committed (T29 diet); reproduce it with
`bench/cortexdb-bench/scripts/ab.sh <base-bin> <head-bin> <out> 3`
on release binaries built at the named SHAs (`5415cad` base,
T1G tip head) — `ab.sh` writes the same compact `summary.json`
directly, with raw samples only in the output dir.

**Bisect first (commit `7d82906`):** the T1F prefix-scan
regression (+56%, orchestrator A/B) is commit `cc56801`
("batched scan materialization"). Bench medians over the T1F
commits (n=9-18/arm, load1 5.1-8.1): T1E 0.1246, prealloc
0.1022, bulk/put 0.1357 (overlapping noise, no read-path
change), mmap 0.1175, **`cc56801` 0.1889 ms/op**. Mechanism,
proven with `examples/profile_scan_t1g.rs` (non-overlapping
6-round medians): the batch path re-touched every BTree node
three times (rows vec → batch → zip) instead of cloning
key+inline value while cache-hot — ~45 µs extra per 1k scan —
and its File path re-pread verified frames whole, and frames
over its 32 MiB budget per row (one 200 MB-frame scan shape
did not finish a pass in 45 s at `cc56801`; T1E code: 2.84 ms/scan).

### T1G A/B table (ms/op: median [min, max], n=9 per arm)

Ratio = best SQLite (default/tuned) median ÷ CortexDB head
median (>1 means CortexDB faster). "Best SQLite" is the
smaller median of the two SQLite arms in the head window.

| Row | 5415cad median [min, max] | HEAD median [min, max] | Best SQLite | HEAD vs SQLite |
| --- | --- | --- | --- | --- |
| single_put full 20B | 0.1621 [0.1531, 0.1856] | 0.1675 [0.1553, 0.1766] | 0.2601 | 1.55x |
| single_put normal 20B | 0.0020 [0.0019, 0.0046] | 0.0019 [0.0018, 0.0043] | 0.0128 | 6.80x |
| single_put full 200B | 0.1665 [0.1594, 0.1803] | 0.1678 [0.1592, 0.1811] | 0.2551 | 1.52x |
| single_put normal 200B | 0.0025 [0.0022, 0.0037] | 0.0021 [0.0021, 0.0023] | 0.0153 | 7.21x |
| single_put full 2048B | 0.2862 [0.2657, 0.3035] | 0.2725 [0.2580, 0.2975] | 0.2708 | 0.99x |
| single_put normal 2048B | 0.0049 [0.0048, 0.0056] | 0.0055 [0.0047, 0.0198] | 0.0371 | 6.71x |
| single_put full 20480B | 0.4387 [0.3852, 0.7037] | 0.4382 [0.4032, 1.5614] | 0.4090 | 0.93x |
| single_put normal 20480B | 0.0310 [0.0291, 0.0578] | 0.0322 [0.0285, 0.0776] | 0.0813 | 2.52x |
| bulk_tx 200B | 0.0037 [0.0031, 0.0041] | 0.0017 [0.0016, 0.0020] | 0.0013 | 0.75x |
| point_get 20B | 0.0013 [0.0012, 0.0020] | 0.0013 [0.0012, 0.0018] | 0.0029 | 2.22x |
| point_get 200B | 0.0018 [0.0017, 0.0022] | 0.0018 [0.0016, 0.0023] | 0.0038 | 2.08x |
| point_get 2048B | 0.0026 [0.0020, 0.0077] | 0.0030 [0.0020, 0.0085] | 0.0050 | 1.66x |
| point_get 20480B | 0.0073 [0.0062, 0.0568] | 0.0044 [0.0039, 0.0525] | 0.0088 | 1.98x |
| prefix_scan_1k 200B | 0.1136 [0.1084, 0.1306] | 0.0721 [0.0658, 0.1447] | 0.1092 | 1.51x |
| fts_top10 (ms/query) | 1.1825 [0.8231, 2.9038] | 1.3519 [0.7861, 1.7959] | 8.1440 | 6.02x |
| open_1m snapshot (ms) | 172.8 [160.8, 207.2] | 216.2 [150.7, 268.0] | — | — |
| open_1m replay (ms) | 595.1 [525.0, 1294.9] | 759.7 [612.1, 907.1] | — | — |
| contention 4proc | 0.1345 [0.1282, 0.2829] | 0.1380 [0.1106, 0.2802] | 0.0366 | 0.26x |

Ordering check for the scan item (exact T1G wording: HEAD
median ≤ T1E median in an interleaved A/B against the T1E
binary): HEAD 0.0693 [0.0658, 0.0730] vs T1E (`bc87345`)
0.0720 [0.0689, 0.0745], n=9/arm, load1 median 5.72, SQLite
flat (0.1320/0.1311 default, 0.1144/0.1161 tuned). **Met.**
The regression is restored to the T1E class; it does not
clearly beat T1E (distributions overlap).

### Verdicts per DB-SPEC target (T1G numbers only)

| # | Target | T1G verdict |
| --- | --- | --- |
| 1 | durable (`Full`) single-put ≥ SQLite `synchronous=FULL` | **met** at 20 B (1.55x) and 200 B (1.52x); parity at 2 KB (0.99x); **missed** at 20 KB (0.93x vs FULL-tuned, 0.98x vs FULL-default) |
| 2 | `Normal` single-put ≥ 3× SQLite `NORMAL` | **met** at 20 B (6.80x), 200 B (7.21x), 2 KB (6.71x); **missed** at 20 KB (2.52x) |
| 3 | 1M puts in one tx ≥ 2× (DB-SPEC) / ≥ 1.0× (T1G item 2) | **missed both**: 0.75x vs best SQLite (5415cad in the same window: 0.35x). Measured phases at 1M (1M-scale profile): closure ~1031 ns/op, encode+CRC ~209 ns/op, write+apply+merge the rest of ~2392 ns/op total pre-fix-window; fixes landed per contributor (snapshot deferral, overlay hasher/cache, pre-image skip, wholesale merge) with before/after A/Bs in each commit body |
| 4 | random point gets ≥ 3× (≥200 B) | **missed**: 200 B 2.08x, 2 KB 1.66x, 20 KB 1.98x. The 8 KiB cache-admission cap (`7c0e520`) cut 20 KB gets 47% median (0.0083 → 0.0044 ms/op in its own A/B); the remainder is BTree descent + clone, unchanged by design |
| 5 | 1k-row prefix scans ≥ 2× | **missed**: 1.51x vs tuned (1.70x vs default 0.1215). The T1G sub-target (≤ T1E median) is met above |
| 6 | FTS top-10 over 100k docs ≥ 2× FTS5 | **met**: 6.02x (1.35 vs 8.14 ms/query; top-10 overlap assertion held in-harness) |
| 7 | open 1M keys + snapshot < 300 ms | **met**: 216 ms median (max sample 268 ms) at batch load ~5.6 |
| 8 | 4-process contention reported | CortexDB 0.138 [0.111, 0.280] ms/op vs SQLite 0.037 ms/op at load ~6.1; final counter exactly 2000 in all 54 contention rows (both engines) |

Full 20 KB (item 3) profile: preallocated sequential
write+`sync_data` 408-478 µs vs append-grown 396-459 µs
(`profile_micro`, load ~3.2) — the same sync class as
SQLite's WAL `fdatasync`; encode 11.8 µs and CRC32C 20 KB
10.7-11.1 µs are ~3% of the 438 µs commit. No lever in the
commit path moves this materially; it is reported missed at
0.93x median with overlapping distributions.

### Regression audit vs 5415cad (T1G item 5 rule)

A row counts as a regression only if >5% slower with
non-overlapping [min, max] distributions. **No row meets
that bar.** Five rows have >5% slower medians with
overlapping distributions (justified here, per spec):
`fts_top10` +14% ([0.82, 2.90] → [0.79, 1.80]; FTS search
code untouched), `open_1m` snapshot +25% and replay +28%
(batch load median 5.58, the highest of the run; ranges
overlap: snapshot [160.8, 207.2] → [150.7, 268.0]),
`point_get` 2 KB +13% ([0.0020, 0.0077] → [0.0020, 0.0085]),
`single_put normal` 2 KB +12% ([0.0048, 0.0056] →
[0.0047, 0.0198]; the SQLite NORMAL-tuned arm moved +43%
across the same windows). Everything else is within ±4% or
faster; bulk (−54% time) and scans (−37%) lead the gains.

### Invariants (T1G item 6)

Torture suite after the last code change: kill-9 50/50,
power-cut 36/36, multi-process contention pass (8000/8000),
fuzz 200/200 with categories identical to T1F (52
corruption-at-open / 48 lazy / 100 tail). `cargo test
-p primecortex-db` 3× consecutive green (114 passed/run,
0 failed); `-p primecortex-memory -p primecortex-core`
468 passed. Cross-version compat (`examples/compat_probe.rs`,
built at both ends): a directory written by `5415cad` opens
and reads byte-identically on HEAD and vice versa (199 keys
checked, identical scan checksum `0x39bfde8d94f67413`).
Windows: `cargo check -p primecortex-db --target
x86_64-pc-windows-gnu` passes locally (target installed via
rustup for this run; MSVC check also passes). `cargo deny
check` clean (root config). No on-disk format change;
snapshot deferral only delays when the periodic snapshot
artifact is written (one commit), never what is acked.
Mappings are still cleared before unlink on every layout
change (`clear_segment_readers` sites untouched).

### Where SQLite still wins (T1G)

- Bulk 1M-in-one-tx (0.75x): SQLite's single C B-tree insert
  path + WAL append vs CortexDB's closure overlay (hash map)
  + group merge + encode/CRC + BTree apply. The removable
  contributors found by profiling were fixed (−54% time vs
  5415cad in the final window); the floor is architectural.
- Point gets at ≥200 B (1.66-2.08x, target 3x): std BTreeMap
  random descent over separately allocated nodes vs
  SQLite's compact cached B-tree pages.
- Scans vs tuned SQLite (1.51x, target 2x): per-row
  key/value allocation in the owned `Vec<(Vec<u8>, Vec<u8>)>`
  return shape bounds both engines; the remaining gap is
  SQLite's tuned page cache on this row.
- `Full` single-put at 20 KB (0.93x) and `Normal` at 20 KB
  (2.52x): sync-dominated / large-value copy paths at parity
  class; see item 3 profile above.
- Contention throughput at load ~6 (0.26x of SQLite's
  ms/op): reported only, no target; correctness (final
  counter 2000 everywhere) holds.

## CortexDB vs SQLite (T1H)

T1H measured 2026-12-15 on the same shared Linux host
(`Linux 6.8.0-151-generic x86_64`, Intel Core Ultra 5 235U,
14 cores). Method: release binaries of integ `0b07365` (base)
and the T1H branch tip `217f761` (head; db commits `afabe73`,
`08aaf21`, `2eefdf5`), interleaved A/B per group via
`bench/cortexdb-bench/scripts/ab.sh` (3 outer rounds × the
harness's 3 internal ABAB repeats = **9 samples per arm per
row**). Overall load1 across the final run: min 1.66, median
3.89, max 5.71 (a parallel builder was active; per-group
medians — single 3.0, bulk 3.7, gets 5.0, scan 4.5, fts 3.7,
open 5.0, contention 5.2 — higher than the orchestrator's
T1G window at 2.1–2.6; every ratio below is computed within
its own interleaved window). Compact summaries (T29 diet; raw
per-sample JSONL is not committed):
`bench/cortexdb-bench/results/ab-t1h-summary.json` (900 samples
collapsed to 100 per-row summaries). The item-4 re-check
(15 samples/arm vs pre-T1G `7abab0e`) is in
`results/ab-t1h-item4-summary.json`. Reproduce either round
with `bench/cortexdb-bench/scripts/ab.sh <base-bin> <head-bin>
<out> 3` on release binaries built at the named SHAs
(T1H: base `0b07365`, head `217f761`; item-4: base `7abab0e`).

### Item 1: contention cost breakdown (before → after)

Solo-child timing isolated the dominant cost before any
lock tuning: one contention child with 0, 1, 500 or 8000
increments all wall-clock ~55–70 ms (exec ~2 ms), i.e. the
window was `Db::open`-bound, not loop-bound. Syscall counts
(LD_PRELOAD shim, this round) at 0 increments: `pread=1025`
— replay's strict zero-tail check walked the whole 64 MiB
preallocated segment in 64 KiB chunks (~50 ms on this
overlayfs), and the four children's opens serialize under
the open-time file lock inside the timed window. Per-op
loop costs at base (timer instrumentation, load ~3):
flock wait averaged ~140 µs/op with starvation bursts
(holder reacquire wins), catch-up ~10 µs/op amortized
(88 of 500 writes caught up, ~14 frames per scan at
~2.7 µs/frame: reopen + header/payload preads + decode),
leader ~6 µs/op.

Fixes, in order: (a) `scan_frames_fast` bounds the
zero-tail check to one 64 KiB window for replay/catch-up/
hint scans (strict scan kept for `verify` and repair-mode
validation; a torn frame always has a nonzero header under
the append protocol, so protocol-reachable outcomes are
identical — pinned by new unit tests); solo open+exit
~65 ms → ~5 ms. (b) Catch-up epoch fast path (unchanged
COMMITSEQ epoch proves the manifest mirror current: no
stat/clone/prefix checks), bounded scans reuse the cached
segment reader handle, peer-frame pre-images only for
observed tables, commits via `pwrite64`. A try-lock spin
for the generator's flock was measured and **not** adopted:
empty-critical-section flock handoff here is ~0.8 µs/op,
and in-db spin variants showed no gain once the open cost
was removed (the earlier spin numbers were
startup-dominated windows). Result: final A/B contention
0.1521 → **0.0144 ms/op** (SQLite 0.0355 in-window,
**2.47×**; dedicated interleaved runs at load ~2.6–3.5:
0.0178–0.0187 vs SQLite 0.0396). Final counter exactly
2000 in all contention rows. New torture suite
`contention8` (8 processes, kill -9 mid-run, counter ==
committed-rows oracle) passes.

### Item 2: bulk 1M-in-one-tx

Phase profile at 1M puts (load ~2): total 1791–1924 ns/op
at base → 849–864 ns/op after; closure-only (aborted)
1010 → 231 ns/op; encode+CRC ~210–245 ns/op (unchanged);
write+apply derived 722 → 391 ns/op. Micro-split of the
base closure (aborted, load ~5): harness key/value
generation 82 ns/op, raw hash-map insert 458 ns/op
marginal, and **dropping the transaction overlay cost
~843 ns/op** (2M scattered vec frees + bucket sweep) —
the overlay (hash inserts + key/value clones + frees)
was pure overhead for put-only transactions. Tx now
appends puts to `ops` only (own reads resolve by backwards
ops scan; the own index — key → op index, no value
clones — materializes on first watched put, and groups
merge without it when no writer is queued ahead:
`unmaterialized_frames` generations, which follower
closures wait out; a Phase-A restart covers tenure ending
during that wait — the existing
`threaded_writers_group_commit` test hangs on the first
cut without it). Final A/B: 0.0018 → **0.0009 ms/op**
(SQLite 0.0013, **1.51×**; dedicated run at load ~2.8:
0.00175 → 0.00080, 1.65×, non-overlapping). T1H item
(≥1.0×) met; the DB-SPEC ≥2× target is still missed.

### Item 3: Full 20 KB syscall parity

Counts per op (LD_PRELOAD shim around a one-arm probe,
500 puts, 0-put baseline subtracted, identical across
3 reps): CortexDB `pwrite` 1.000, `fdatasync` 1.000,
`flock` 2.000, 20,516 bytes written; SQLite FULL
`pwrite` 21.496, `fsync` 1.024, `pread` 5.170, 54,788
bytes. Same syncs per commit (1), fewer and larger
writes on the CortexDB side — no extra sync/write gap
exists to close. Final A/B median is nevertheless
0.89× (0.5016 vs 0.4461 ms/op) with broadly overlapping
ranges at load ~3–5: sync latency dominates both engines
and the residual delta is window noise, as in T1G.

### Item 4: flagged medians re-checked (15 samples/arm)

Interleaved A/B of pre-T1G `7abab0e` vs T1H head,
5 outer rounds × 3 internal = 15 samples/arm, load1
min 1.96 / median 2.86 / max 3.79:

| Row | 7abab0e median [min, max] | HEAD median [min, max] | HEAD/base |
| --- | --- | --- | --- |
| single_put normal 2048B | 0.00584 [0.00484, 0.08385] | 0.00565 [0.00460, 0.00891] | 0.97x |
| single_put full 20B | 0.16706 [0.15187, 0.39760] | 0.16660 [0.14254, 0.42566] | 1.00x |
| point_get 20B | 0.00122 [0.00109, 0.00163] | 0.00117 [0.00108, 0.00193] | 0.96x |

None meets the regression bar (>5% slower with
non-overlapping ranges at 15 samples): the orchestrator's
+35 %/+14 %/+21 % medians were small-n/load noise. No
bisect was needed. (Normal 20 B moved +41% median in the
same run with heavily overlapping ranges — a ~2 µs/op
row, not proven.)

### T1H final A/B table (ms/op: median [min, max], n=9 per arm)

Ratio = best SQLite (default/tuned) median in the head
window ÷ CortexDB head median (>1 = CortexDB faster).

| Row | 0b07365 median [min, max] | HEAD median [min, max] | Best SQLite | HEAD vs SQLite |
| --- | --- | --- | --- | --- |
| single_put full 20B | 0.2394 [0.1585, 0.4457] | 0.1727 [0.1577, 0.9112] | 0.2820 | 1.63x |
| single_put normal 20B | 0.0026 [0.0019, 0.0046] | 0.0025 [0.0017, 0.0036] | 0.0156 | 6.15x |
| single_put full 200B | 0.1957 [0.1630, 0.8782] | 0.1787 [0.1633, 0.2653] | 0.2703 | 1.51x |
| single_put normal 200B | 0.0037 [0.0021, 0.0041] | 0.0034 [0.0020, 0.0052] | 0.0158 | 4.62x |
| single_put full 2048B | 0.2830 [0.2593, 0.3345] | 0.2935 [0.2561, 0.6584] | 0.2774 | 0.95x |
| single_put normal 2048B | 0.0050 [0.0046, 0.0114] | 0.0060 [0.0047, 0.0226] | 0.0415 | 6.88x |
| single_put full 20480B | 0.4742 [0.4220, 0.5981] | 0.5016 [0.4230, 2.2576] | 0.4461 | 0.89x |
| single_put normal 20480B | 0.0471 [0.0300, 0.1611] | 0.0491 [0.0300, 0.1829] | 0.1328 | 2.70x |
| bulk_tx 200B | 0.0018 [0.0017, 0.0022] | 0.0009 [0.0008, 0.0010] | 0.0013 | 1.51x |
| point_get 20B | 0.0015 [0.0013, 0.0018] | 0.0014 [0.0012, 0.0016] | 0.0035 | 2.58x |
| point_get 200B | 0.0024 [0.0016, 0.0030] | 0.0022 [0.0018, 0.0030] | 0.0040 | 1.78x |
| point_get 2048B | 0.0031 [0.0021, 0.0124] | 0.0029 [0.0021, 0.0102] | 0.0052 | 1.81x |
| point_get 20480B | 0.0043 [0.0029, 0.0529] | 0.0045 [0.0040, 0.0611] | 0.0095 | 2.09x |
| prefix_scan_1k 200B | 0.0676 [0.0622, 0.0725] | 0.0689 [0.0648, 0.0706] | 0.1128 | 1.64x |
| fts_top10 (ms/query) | 1.0984 [0.8368, 1.4184] | 1.0389 [0.9289, 1.3061] | 6.2697 | 6.04x |
| open_1m snapshot (ms) | 169.08 [137.05, 200.74] | 124.90 [118.78, 131.74] | — | — |
| open_1m replay (ms) | 647.21 [567.59, 820.38] | 667.86 [538.98, 796.87] | — | — |
| contention 4proc | 0.1521 [0.1299, 0.1794] | 0.0144 [0.0104, 0.0183] | 0.0355 | 2.47x |

### Verdicts per DB-SPEC target (T1H numbers only)

| # | Target | T1H verdict |
| --- | --- | --- |
| 1 | durable (`Full`) single-put ≥ SQLite `synchronous=FULL` | **met** at 20 B (1.63x) and 200 B (1.51x); parity at 2 KB (0.95x, overlapping); 20 KB median 0.89x with overlapping ranges and proven syscall parity (item 3) |
| 2 | `Normal` single-put ≥ 3× SQLite `NORMAL` | **met** at 20 B (6.15x), 200 B (4.62x), 2 KB (6.88x); **missed** at 20 KB (2.70x) |
| 3 | 1M puts in one tx ≥ 2× (DB-SPEC) / ≥ 1.0× (T1H item 2) | **T1H met** (1.51x in final window, 1.65x dedicated); DB-SPEC 2× still missed — remaining costs are encode+CRC (~226 ns/op) and B-tree apply/write (~390 ns/op derived) |
| 4 | random point gets ≥ 3× (≥200 B) | **missed**: 200 B 1.78x, 2 KB 1.81x, 20 KB 2.09x (20 B: 2.58x) |
| 5 | 1k-row prefix scans ≥ 2× | **missed**: 1.64x vs best SQLite |
| 6 | FTS top-10 over 100k docs ≥ 2× FTS5 | **met**: 6.04x (1.04 vs 6.27 ms/query) |
| 7 | open 1M keys + snapshot < 300 ms | **met**: 124.9 ms median (max sample 131.7 ms) at batch load ~5.0 |
| 8 | 4-process contention reported (T1H: ≥1.0× SQLite) | **met**: CortexDB 0.0144 [0.0104, 0.0183] ms/op vs SQLite 0.0355 at load ~5.2 (2.47x); final counter exactly 2000 in all 54 contention rows (both engines) |

### Regression audit vs 0b07365 (T1H item 5 rule)

A row counts as a regression only if >5% slower with
non-overlapping [min, max] distributions. **No row meets
that bar.** Three rows have >5% slower medians with
overlapping distributions (justified here):
`single_put normal` 2 KB +21% ([0.0046, 0.0114] →
[0.0047, 0.0226]; the 15-sample item-4 check against
pre-T1G shows this row flat at 0.97x), `single_put full`
20 KB +6% ([0.4220, 0.5981] → [0.4230, 2.2576];
sync-noise row, item 3 counts proven), `point_get` 20 KB
+5% ([0.0029, 0.0529] → [0.0040, 0.0611]). Everything
else is within ±4% or faster; contention (−91% time),
bulk (−51%) and snapshot-open (−26%) lead the gains.
Load during this run (median 3.89, groups to 5.7) was
well above the orchestrator's T1G window, which widens
every range above.

### Invariants (T1H item 6)

Gate on the T1H tip: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -- -D warnings`
clean; `cargo test -p primecortex-db` green 3×
consecutive (117 passed/run across 25 suites, incl. 3 new
fast-scan tests); `-p primecortex-memory
-p primecortex-core` green; bench `cargo test --release`
green + `--self-check` pass; `cargo deny check` clean
(root and bench configs); Windows
`cargo check -p primecortex-db` passes for both
`x86_64-pc-windows-gnu` and `x86_64-pc-windows-msvc`.
Torture suite after the last code change (appended to
`results/torture.jsonl`): kill-9 50/50, power-cut 36/36,
multi-process contention pass (8000/8000), **new
contention8 kill-9 pass** (8 writers × 600 increments,
child 3 killed at seeded 244 ms, final counter ==
committed rows), fuzz 200/200 with categories identical
to T1F/T1G (52 corruption-at-open / 48 lazy / 100 tail).
Cross-version compat (`examples/compat_probe.rs`, built
at both ends): a directory written by `0b07365` opens and
reads byte-identically on HEAD and vice versa (199 keys
checked, identical scan checksum
`0x39bfde8d94f67413` — the same value T1G recorded). No
on-disk format change: frame, manifest and snapshot
encodings are untouched; the fast scan only narrows how
much of the preallocated zero tail a replay/catch-up
scan must read to conclude the logical end, and the
lazy overlay changes only in-memory transaction scratch
(durability of every commit is unchanged; follower
closures wait for unmaterialized generations to apply
instead of reading a materialized overlay).

### Where SQLite still wins (T1H)

- Bulk vs the DB-SPEC 2× target (1.51×): encode+CRC and
  B-tree apply are now the floor; SQLite's single C
  B-tree insert path + WAL append remains hard to beat
  by 2×.
- Point gets at ≥200 B (1.78–2.09×, target 3×) and
  scans vs tuned SQLite (1.64×, target 2×): unchanged
  from T1G — std BTreeMap descent and per-row allocation
  in the owned return shapes bound both engines; T1H
  did not touch the read-materialization paths.
- `Full` single-put at 20 KB (0.89× median, overlapping
  ranges): syscall counts prove parity (1 sync/commit,
  fewer bytes); the median delta is sync-latency noise
  on this filesystem.
- `Normal` single-put at 20 KB (2.70×, target 3×):
  large-value copy paths at parity class, as in T1G.

## CortexDB vs SQLite (T1I)

Round 5 (`feat/pcx5-dbperf5` from integ `7c2e656`; A/B base
`7c2e656` vs head `ae28f16`+docs). Targets: Full 20 KB ≥1.0×,
point_get ≥3×, prefix_scan ≥2×, bulk ≥2×, Normal 20 KB ≥3×.
Load during the final A/B: load1 min 2.01 / median 3.07 /
max 10.84 (parallel builder; per-row ranges in
`results/ab-t1i-summary.json`, n=15/arm for single_put/bulk_tx,
n=9/arm elsewhere). Rows marked *(load-sensitive)* move
measurably with host contention; their quiet-host values are
the orchestrator's re-measurement to make — the mechanism
evidence per row is below so the direction is checkable.

### Item 1: Full 20 KB (0.88× → 1.83×)

Cost split measured three ways (no `strace`/`perf` on the
bench host): a Python pattern probe of
write+`fdatasync` on this filesystem, in-engine phase probes,
and the interleaved A/B. Writing a 20 KB frame into a sparse
preallocated hole charged block-allocation metadata to the
commit's sync (~350 µs median at 20 KB, growing with frame
size; ~140 µs flat into already-written blocks at every size;
`fallocate` extents charge the same conversion at write
time). Segment creation now zero-writes+syncs the first
8 MiB window and the commit writer extends the window ahead
of the logical end (`ensure_zero_ahead`, no-op under
`IoHook`/append-grown mode): bytes past the logical end stay
zero, so format, recovery and downgrade are unchanged and a
crash discarding the allocation is harmless. Hardware
CRC32C (SSE4.2, ~10 GB/s vs slicing-by-8 ~1.8 GB/s at 20 KB)
removes a further ~9 µs/frame. Crash tests
`tests/prealloc.rs` (4 tests) pin zero tails, rotation and
power-loss-truncated tails; proven red against nonzero-fill
and sparse-creation variants (temporarily broken builds).

### Item 2: point_get (tree walk → hash point index)

Raw probes (200k keys): `BTreeMap` random get ~1.1 µs vs
hash probe + clone ~0.2 µs — the tree walk was nearly all of
`point_get`; catch-up/lock overheads measured negligible.
`State` now mirrors every ref in a per-table hash index
(fast hasher; inline values duplicated as owned bytes, file
values as copy-only locators through the verified-frame
path), maintained at every mutation site and rebuilt
wholesale at snapshot parse (deferred to first read, see
below), hint-apply undo and compaction candidates.
Frame apply is two-phase (plan → ordered maps → plan
replay) at commit, peer catch-up and replay: interleaving
index allocations with tree allocations during seeding
scattered the tree heap layout and slowed prefix scans
~30% (measured, then fixed). Model-based test
`tests/point_index.rs` mirrors a BTreeMap oracle across
replay/snapshot/hint/compaction assembly; red/green proven
with `index_remove` disabled. Warm-path p50 ratios vs best
SQLite in the final A/B: 20 B 3.64×, 200 B 2.43×, 2 KB 2.94×,
20 KB 2.81× *(load-sensitive; ms/op medians in the table
include first-touch CRC verification outliers in rep 0)*.

### Item 3: prefix_scan_1k (1.60×, parity with base)

Successor-bound ranges measured 1.5–2× *slower* interleaved
(reverted); the owned-return floor (iteration + two clones
per row, raw probe 35.5/50.3/67.1 µs per 1k rows) stands.
Two allocator-churn regressions were found and removed by
isolation A/Bs: converting inline bytes to `Arc` anywhere
in apply/replay (ref storage, plan building, insert-time
conversion) regressed scans ~2× vs base (0.136 vs 0.068 ms
medians, SQLite control arm flat) — entries and refs now
clone plain `Vec` bytes exactly as pre-T1I. Final scan:
head/base 1.089 (ranges overlap), parity restored, 2×
target not reached.

### Item 4: Normal 20 KB median shift re-check (15/arm)

Interleaved vs `7c2e656` (which contains `c9752fa`): head
0.039534 [0.026641–0.070657] vs base 0.037445
[0.029682–0.048162] ms/op — ranges overlap heavily at
median load1 3.07; the T1H +29% median shift is not
reproduced as a resolution-grade effect at this load, and
the hardware-CRC saving (~9.6 µs/op at 20 KB, ~25% of the
T1H median) is the mechanism expected to erase it. Ratio
vs best SQLite (NORMAL-default, head arm): 2.37× — below
the 3× target at this load *(load-sensitive)*.

### Item 5: bulk_tx (1.35× under load; collect + index build)

Fresh-table ascending put runs ≥250k ops take a collect
bulk-build (one bulk tree build instead of per-op inserts;
raw probe ~100 vs ~240 ns/op incl. generation) with the
point index built from the finished map at exact capacity;
smaller frames keep per-op apply. The observed-table gate
reads the new table's name from its lead registration op
(pinned by a 250k-put maintainer-notification regression
test). Head/base in the final A/B: 1.182 (ranges overlap:
head [0.000771–0.001688], base [0.000786–0.001683]) —
CPU-bound bulk inflates most under the parallel builder;
the 2× target is not proven at this load *(load-sensitive)*.

### T1I final A/B table (ms/op: median [min, max])

| row | size | class | head | base `7c2e656` | head/base | best SQLite (head arm) | ratio |
|---|---|---|---|---|---|---|---|
| single_put | 20 | Full | 0.165641 [0.145969–0.401536] | 0.160798 [0.146583–0.323597] | 1.030 | 0.264883 FULL-default | 1.60 |
| single_put | 200 | Full | 0.161028 [0.146994–0.180658] | 0.170827 [0.154704–0.197178] | 0.943 | 0.276516 FULL-tuned | 1.72 |
| single_put | 2048 | Full | 0.162434 [0.149417–0.414252] | 0.295909 [0.257218–0.737875] | 0.549 | 0.288387 FULL-tuned | 1.78 |
| single_put | 20480 | Full | 0.234976 [0.200468–0.825431] | 0.445563 [0.418005–0.520650] | 0.527 | 0.429170 FULL-default | 1.83 |
| single_put | 20 | Normal | 0.002139 [0.001797–0.003490] | 0.002299 [0.001703–0.002854] | 0.930 | 0.015278 NORMAL-tuned | 7.14 |
| single_put | 200 | Normal | 0.002260 [0.001963–0.004945] | 0.002094 [0.001974–0.004287] | 1.079 | 0.016854 NORMAL-tuned | 7.46 |
| single_put | 2048 | Normal | 0.005484 [0.004329–0.019740] | 0.005414 [0.004644–0.022311] | 1.013 | 0.036520 NORMAL-tuned | 6.66 |
| single_put | 20480 | Normal | 0.039534 [0.026641–0.070657] | 0.037445 [0.029682–0.048162] | 1.056 | 0.093755 NORMAL-default | 2.37 |
| point_get | 20 | Normal | 0.000743 [0.000658–0.000884] | 0.001251 [0.001105–0.001903] | 0.594 | 0.002860 NORMAL-tuned | 3.85 |
| point_get | 200 | Normal | 0.001590 [0.001528–0.001946] | 0.001934 [0.001663–0.003160] | 0.822 | 0.003845 NORMAL-tuned | 2.42 |
| point_get | 2048 | Normal | 0.002451 [0.001639–0.005452] | 0.002555 [0.002003–0.012280] | 0.959 | 0.004923 NORMAL-default | 2.01 |
| point_get | 20480 | Normal | 0.006264 [0.004202–0.043731] | 0.004827 [0.004418–0.052705] | 1.298 | 0.010124 NORMAL-tuned | 1.62 |
| prefix_scan_1k | 200 | Normal | 0.071539 [0.064253–0.091279] | 0.065715 [0.062637–0.067729] | 1.089 | 0.114701 NORMAL-tuned | 1.60 |
| bulk_tx | 200 | Normal | 0.001096 [0.000771–0.001688] | 0.000927 [0.000786–0.001683] | 1.182 | 0.001475 NORMAL-tuned | 1.35 |
| contention | 8 | Normal | 0.010828 [0.009321–0.022151] | 0.012057 [0.008455–0.018963] | 0.898 | 0.034162 NORMAL-tuned | 3.15 |
| fts_top10 | 0 | Normal | 1.124660 [0.902125–1.548453] | 1.468022 [0.943125–1.854244] | 0.766 | 7.458914 NORMAL-default | 6.63 |
| open_1m snapshot | 200 | — | 379.5 ms [100.8–424.9] | 165.1 ms | 2.30 | — | — |
| open_1m replay | 200 | — | 1746.6 ms [1131.3–2257.0] | 1193.2 ms | 1.46 | — | — |

Raw samples (scratch, regenerated with `scripts/ab.sh
<base> <head> <out> 5` for single/bulk and `3` for the rest):
compact summary committed at `results/ab-t1i-summary.json`.
`open_1m` snapshot-open no longer builds the point index
(deferred to first read; maintenance skips while pending),
so its remaining delta vs base in this loaded run is
parse-path load asymmetry — the mechanism is parity by
construction. Replay-open pays two-phase plan building per
frame (+46% under load *(load-sensitive)*).

### Verdicts per T1I target (loaded-host numbers above)

- Full 20 KB ≥1.0×: **1.83×** ✓ (target row reached;
  zero-ahead allocation + hardware CRC).
- Full 2 KB margin: **1.78×** ✓ (was 1.05×).
- point_get ≥3×: 20 B 3.85× ✓; 200 B/2 KB/20 KB
  2.42/2.01/1.62× on ms/op medians (warm p50s 2.43/2.94/
  2.81×) — not proven at this load *(load-sensitive)*.
- prefix_scan ≥2×: 1.60× ✗ (parity with base restored;
  successor ranges and Arc conversions both measured
  worse and reverted).
- bulk ≥2×: 1.35× ✗ under load *(load-sensitive)*;
  head/base ranges overlap.
- Normal 20 KB ≥3×: 2.37× ✗ under load
  *(load-sensitive)*; item-4 shift not reproduced at
  resolution (ranges overlap, n=15/arm).

### Invariants (T1I)

Gate on the T1I tip: `cargo fmt --all -- --check` clean;
`cargo clippy --workspace --all-targets -j 6 -- -D warnings`
clean; `cargo test -p primecortex-db -j 6` green 3×
consecutive (139 passed/run, incl. 4 prealloc crash tests,
2 point-index model/gate tests, 1 hardware-CRC equivalence
test); `-p primecortex-memory -p primecortex-core
-p primecortex-vault -j 6` green (547 passed); bench
`cargo test --release` green (11 passed) + `--self-check`
ALL PASS. Torture (release `torture` binary, final tree):
kill9 50/50, powercut 36/36, contention pass,
contention8 pass, fuzz 200/200. No new dependencies.
Cross-version compat (`examples/compat_probe.rs`, built at
`7c2e656` and HEAD): a directory written by `7c2e656`
opens/reads byte-identically on HEAD and vice versa
(identical checksum `0x39bfde8d94f67413`). No on-disk
format change: frame, manifest and snapshot encodings are
untouched — zero-ahead writes only already-zero bytes past
the logical end, the point index is memory-only state, and
hardware CRC32C produces identical digests (equivalence
test on CPU-detected path vs slicing reference).

### Memory cost of the point index (T1I review)

Measured with a counting global allocator (live requested
bytes) plus `VmRSS` from `/proc/self/status`, same probe
source built against `7c2e656` and HEAD (scratch crate, not
shipped). Datasets: 200k keys (`k%08d`), seeded in 5k-put
txs (20 B / 2048 B values) or one 1M-put tx (200 B, bulk
shape); Normal durability. Points: A = after seeding (same
handle), B = after reopen, C = after first point get.
Deltas are vs the empty-open baseline of the same run;
bytes/key = live delta / keys.

| dataset | point | base live (B/key) | head live (B/key) | head−base B/key | base RSS | head RSS |
|---|---|---|---|---|---|---|
| get20 (200k×20 B) | A seeded | 39,221,323 (196.1) | 64,158,349 (320.8) | +124.7 | 49,540 KiB | 81,036 KiB |
| get20 | B reopened | 39,056,163 (195.3) | 63,993,189 (320.0) | +124.7 | 49,540 KiB | 88,364 KiB |
| get2k (200k×2 KB) | A seeded | 45,367,622 (226.8) | 66,304,648 (331.5) | +104.7 | 145,232 KiB | 141,580 KiB |
| get2k | B reopened (snapshot) | 19,840,325 (99.2) | 19,840,325 (99.2) | 0.0 (deferred) | 145,232 KiB | 141,580 KiB |
| get2k | C after first get | 19,845,037 (99.2) | 40,782,055 (203.9) | +104.7 | 155,344 KiB | 151,692 KiB |
| bulk1m (1M×200 B) | A seeded* | 589,284,508 (589.3) | 875,280,246 (875.3) | +286.0 | 859,988 KiB | 1,168,872 KiB |
| bulk1m | B reopened | 375,284,347 (375.3) | 737,376,957 (737.4) | +362.1 | 536,412 KiB | 808,088 KiB |

\* A for bulk1m retains the probe's own pre-generated value
vecs (~200 MB, both binaries); B is the steady-state point
the bench rows measure from. Live-allocation counts track
the same story: head−base = +400,005 allocs for get20
(2.00/key: key clone + inline value clone), +200,005 for
get2k (1.00/key: key clone only — locators copy), +2,000,005
for bulk1m at B (2.00/key). Decomposition of the bulk
+362 B/key (estimate): inline value clones 200 B/key +
hash-table buckets/slack ~120–150 B/key + key clones ~9
B/key requested. The deferral is visible at get2k B:
byte-identical live totals (19,840,325) until the first
get triggers the one-time rebuild (+20.9 MB). RSS includes
glibc-retained freed heap and mmap'd segment pages, so it
is the looser number (bulk B: RSS +271,676 KiB vs live
+362,092,610 B; get20 B: RSS +38,824 KiB vs live
+24,937,026 B). Live requested bytes are the tighter
measure; both are reported so the trade-off is auditable.
The point index roughly doubles steady-state heap for
inline-heavy tables (bulk B: 375→737 MB) — that is the
RAM price of the point_get ratios above.

### Open regressions fixed + index threshold (T1I review)

Orchestrator quiet-host A/B (load1 1.51–3.30) confirmed the
Full rows and point_get 20 B, but blocked on open: snapshot
378.1 ms median (bimodal 85/~380) vs base 87.7 ms, replay
1046.3 ms vs 709.5 ms (+47%, ranges disjoint). Phase
profile (probe vs bench binary, both paths):

- Snapshot open itself never rebuilt the index (deferred);
  clean-process opens measure ~95 ms before and after.
  The bimodal slow reps in the bench process track the
  previous rep's untimed sanity get triggering the deferred
  rebuild (~340 MB churn with 200 B inline clones), which
  evicts the ~230 MB snapshot file from pagecache/arenas
  for the next timed parse (reproduced 80/440/97 ms across
  reps; base has no rebuild churn and stays ~88 ms).
- Replay open paid per-frame plan clones (key + ≤512 B
  value clones) plus 1M hash inserts on top of decode +
  ordered inserts (probe 995–1073 ms vs base-class ~710).
- Zero-ahead on open: no writes on existing-DB open (no
  `ensure_zero_ahead` call sites in recovery/`Db::open`;
  segment creation zero-writing is creation-time only).

Fixes: full-replay loads now mark the index pending (like
snapshot loads) and skip plan building entirely — replay
pays decode + ordered inserts only; the index builds once
on first `Db::read`. The mirror atomic is synced at
catch-up/compaction state installs. Point entries now
duplicate only values ≤ `POINT_INLINE_MAX_BYTES` (64 B);
larger inline values store locators (threshold table
below). Contention path: peer leaders zero windows ahead
as they cross them, but a cached handle's mark lags peer
appends, so its next commit re-zeroed a peer-zeroed window
under the file lock (once per boundary per process —
steady-state commits inside a window never extend);
generation-start alignment raises the mark past peer
appended logical ends (`prealloc::align_allocated`, unit
test + alternating-handles crossing test).

Threshold measurement (counting-allocator probe, C =
index built; point_get = 50k random-get stream):

| value size | before: live B/key (C) | after: live B/key (C) | point_get before (A seeded / C reopened) | point_get after (C) |
|---|---|---|---|---|
| 20 B | 320.0 | 320.0 (inline ≤64) | 628 / 604 ns | 522 ns |
| 200 B | 343.4 | 308.4 (locator) | 689 (inline clones) / 2046 (locator via snapshot refs) | 1836 ns |
| 2048 B | 203.9 | 203.9 (locator) | 4507 / 4183 ns | 4454 ns |
| bulk 200 B (1M) | 737.4 at reopen (built in replay) | 375.3 at reopen (= base; deferred), 537.4 after first get | 957 (A) / 1110 (C) | 9856 ns at A* / 2238 (C) |

\* A after includes the one-time deferred rebuild inside the
first timed loop; bench point_get rows reopen seeded
datasets (already locator path via snapshot refs before
this change), and an interleaved bench gets check after
the fix shows 200 B head/base 0.905 (was 0.95 in the
orchestrator run) — no bench-protocol regression. Seeded-
handle bulk gets do pay locator reads (1110→2238 ns at
load ~5 in-probe) — that is the deliberate trade for
−200 B/key of duplicated values.

Interleaved open A/B after the fix (own run, 5 rounds,
15/arm, load1 min/med/max 2.01/3.07/10.84 overall;
open-chunk load med 3.33): snapshot head **88.8 ms**
[75.3–108.6] vs base 88.9 ms [79.3–108.7] (**0.999×**, no
slow mode in 15 samples); replay head **669.4 ms**
[592.5–728.3] vs base 691.9 ms [651.8–803.8] (**0.968×**).
Both within the +10% target. First-get rebuild cost after
reopen: 200k entries ~26–35 ms, 1M entries ~382 ms
(one-time, on first read).

## Disk footprint (T1J adaptive zero-ahead window)

T1J replaces the fixed 8 MiB creation window (T1I) with a
256 KiB initial window; the writer doubles the extension
step (256 KiB, 512 KiB, 1 MiB, ... ) up to the same 8 MiB cap
as the log grows, with the same ordering (zero-write before
the frames it covers, same generation sync) and peer-append
alignment. Segment files stay preallocated at 64 MiB
apparent size; only the zero-written (real) prefix shrinks
for small stores. Measured with a footprint probe (open,
N single puts of 20 KB values, drop, `st_blocks` x 512 per
segment file; `auto_compact` off and no periodic snapshots
in both arms), a998bde vs the T1J head on this host:

| store | a998bde real | head real | apparent (both) |
|---|---|---|---|
| fresh (open + 1 small put) | 8,388,608 B | 262,144 B | 67,108,864 B |
| ~1 MB (52 x 20 KB puts) | 8,388,608 B | 1,048,576 B | 67,108,864 B |
| ~50 MB (2600 x 20 KB puts) | 58,720,256 B | 58,720,256 B | 67,108,864 B |

At 50 MB both arms sit at the same mark (logical end plus
one cap-sized overshoot step), as expected once the step
reaches the cap. This is a footprint measurement, not a
performance A/B; the orchestrator re-measures the bench on a
quiet host. `Options::prealloc_initial_bytes` /
`prealloc_max_bytes` (`0` = defaults) tune the window; see
the `prealloc` module doc for the amortised extension cost
(at most one step, at most cap bytes, per crossing commit;
total zero-write <= logical bytes + cap per segment).
