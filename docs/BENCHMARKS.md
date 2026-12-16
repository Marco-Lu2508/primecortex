# PrimeCortex benchmarks

Honest measurement log. Every number here is either **measured** (with
date, machine, method and command) or explicitly marked **nicht
gemessen** ("not measured"). There are no placeholder numbers and no
marketing claims: PrimeCortex is "better than Hermes / Prime /
Claude Code / Codex / pi" only on rows measured below with the same
model and the same tasks (Blueprint §2.8, §3 Phase 3).

The round-by-round history (T1A…T1J sections, pilots, verdict
tables) moved unchanged to [`docs/benchmarks/HISTORY.md`](benchmarks/HISTORY.md)
at 1.0.0-rc.1; this file keeps the current methodology and the
release-candidate results.

## Methodology

### CortexDB vs SQLite A/B (`bench/cortexdb-bench/scripts/ab.sh`)

Two release `cortexdb-bench` binaries (base SHA, head SHA) are
compared interleaved: `ab.sh BASE_BIN HEAD_BIN OUT_DIR ROUNDS
GROUPS`. Execution order alternates and rotates the starting
binary per round/group (`ab.sh` header; inside one binary,
`ctx::REPEATS = 3` interleaved ABAB repeats per row with
`swap_order` alternating which engine runs first), so host load
drift does not favour either side. The RC1 run uses 5 outer
rounds: 5 × 3 internal repeats = **15 samples per arm per row**
(the script default of 3 rounds gives the historical 9
samples/arm). One untimed warmup round per engine; OS page cache
warm; caches as opened; release binaries only.

Each row is reported as **median [min, max]** ms/op over its
samples (`ab.sh` `stats()`; `scripts/summarize.py` produces the
same shape for single-binary runs). Ratio = best SQLite median
(default/tuned, in the head window) ÷ CortexDB head median
(>1 means CortexDB faster); head/base >1 means the head is
slower. **Overlap rule:** a row counts as a regression only if
>5% slower with non-overlapping [min, max] ranges; a median
slowdown with overlapping ranges is reported as parity/noise,
never as a win or a loss (the T1G regression-audit rule,
kept here verbatim). Host load (`load1` per row, min/median/max
in `summary.json`) is recorded and stated next to every table;
an A/B taken while other builds or benchmarks share the host
is void and is re-taken on a quiet host. Raw per-sample JSONL
stays out of git; the committed artifact is the compact
per-row `summary.json` from `ab.sh` (row, size, engine,
variant, arm → n, median/min/max, load1 range). Groups:
`single,bulk,gets,scan,fts,open,contention`.

### Harness bench (Bank v3, live model, Hermes arm)

`primecortex bench harness` runs the neutral **Bank v3**
(`bench/taskbank/`: 37 tasks — 6 artifact, 13 browser, 11 shell,
7 code; v2's 12 tasks kept as a regression subset). Every task
runs in a fresh temp workspace seeded from its `seed/` tree;
browser tasks are served by one shared fixture server
(`primecortex bench serve-fixtures`) used identically by the
in-process runner and the Hermes arm, so both arms see
byte-identical sites. Scoring is artifact-state checks from
`bank.toml` (`file_exists`, `file_contains`, `command_exit0`,
…), with the bank-side `pristine/` test tree restored over the
workspace before checks for code tasks, so agent edits to tests
cannot change the verdict. The loader rejects a bank whose
prompt contains a check's answer needle (per-check
`allow_in_prompt` exemptions aside).

Live rows use **Muse Ember 1.1 via an OpenAI-compatible
router (LutzRouter)**, the same model on every row (**3 runs**
per task per arm), `--approval auto`, and the default `smart`
profile (the CLI default users get; `--profile rich` reproduces
the all-schemas-upfront setup). Every row's `note` stamps
`approval=…; profile=…; tools=<a,b,…>` (bounded executed-tool
sequence, ≤20 names) and `git_src=` (where `git_sha` came from:
build-time stamp, cwd HEAD fallback, or `unknown`), so a step
gap can be explained from the row alone. Tokens/cost are
`null` unless the harness actually reports them; a failed run
is a failed row, never retried or dropped. At ~97%+ pass on
both arms the comparison is a tie at the ceiling and steps /
tokens are secondary signals, not a winner.

The **Hermes arm** runs the same bank, model and scoring code
by the manual operator procedure in
[`BENCHMARK-HERMES-ARM.md`](BENCHMARK-HERMES-ARM.md) (pinned
bank copy, one browser session per task, `bench score` on the
post-run workspace, one `BenchRow` JSON per run). Rows merge
via `primecortex bench harness report`; fake (`arm: "fake"`)
rows stay in their own offline block and never merge into live
aggregates.

### Learning track (`bench harness --learning`)

Three task families × ≥4 instances, persist vs fresh arms (one
pass per instance per arm; `--runs > 1` refused with
`--learning`): the persist arm's step/token change on
instances 2..N relative to fresh is the learning effect, and
its significance is the two-sided **permutation test**
(`bench-compare.py --learning`, 10000 shuffles per family,
20000 pooled; without p < 0.05 the effect is "not shown", and
with no lesson written a pass measures nothing). The full
track description, note stamps and counting-correction history
are in "Task bank v3 + learning-effect track (T30)" below.

## How to measure

| Measurement | Command / entry point | What it proves |
| --- | --- | --- |
| Harness contract (offline) | `primecortex eval` (fake provider, deterministic scenarios in `primecortex-eval`, labelled `contract` in output) | Loop correctness, tool use, guardrails. **Not** model quality. |
| Cold start | `primecortex_eval::perf::measure_cold_start_median` (binary start → REPL ready; `repl` with EOF stdin) | Startup latency of our own binary. Unit test only asserts sanity (< 30 s); budgets below are targets. |
| Turn latency (harness overhead) | `primecortex_eval::perf::measure_latency` (fake provider through the real loop) | Loop/stream overhead excluding provider TTFT. |
| Tokens per scenario | `primecortex_eval::perf::measure_token_scenario` (+ `TurnOutcome::usage`) | Usage accounting path. Fake-provider tokens are nominal (1/1) — live numbers need a live run. |
| Live quality (opt-in) | Same scenarios against a real provider (`PRIMECORTEX_API_KEY` set), 2 runs per arm | The only basis for cross-harness "better" claims. |
| Cross-harness comparison | Fixed task set, same model, Hermes / Prime / Claude Code / Codex / pi / PrimeCortex | Phase-3 eval report (Blueprint §2.8). Requires the other harnesses installed locally; results recorded per run in [`benchmarks/HISTORY.md`](benchmarks/HISTORY.md). |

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


## Results (1.0.0-rc.1)

<!-- RC1-RESULTS -->

All numbers below were measured by the orchestrator on the release
host (Intel Core Ultra 5 235U, 15 GB, Linux 6.8) and are reproducible
with the scripts named in the methodology. "×" = speed-up versus the
best SQLite configuration in the same run (higher is better).

### CortexDB vs SQLite (final A/B, 15 samples per arm)

Base `a998bde` vs head `d32f94a` (the CortexDB code of this release),
load1 1.13 / 2.26 / 3.35 (min / median / max). Medians; every
head-vs-base shift lies inside overlapping min–max ranges. Raw
samples: `pc-plan/evidence-t1j-ab/summary.json` (orchestrator) and
`bench/cortexdb-bench/results/`.

| Row | Size | Durability | CortexDB vs best SQLite |
|---|---|---|---|
| single_put | 20 B / 200 B / 2 KB / 20 KB | FULL (fsync per commit) | 1.63× / 1.75× / 1.78× / 1.55× |
| single_put | 20 B / 200 B / 2 KB / 20 KB | NORMAL | 5.48× / 5.44× / 6.49× / 2.60× |
| point_get | 20 B / 200 B / 2 KB / 20 KB | — | 3.54× / 2.08× / 1.92× / 1.73× |
| prefix_scan_1k | 200 B | — | 1.63× |
| bulk_tx | 200 B | NORMAL | 2.18× |
| contention (8 writers) | — | NORMAL | 1.95× |
| fts_top10 | — | — | 9.08× |
| open_1m (1 M keys) | 200 B | snapshot / replay | 89.5 ms / 639 ms (no SQLite equivalent) |

**No row is slower than SQLite.** Disk footprint after T1J: a fresh
store costs 0.26 MB real disk (was 8.4 MB), 1 MB of data 1.0 MB,
50 MB of data 58.7 MB (unchanged). Durability: torture suite ALL
PASS on the release tree (kill -9 50/50, power-cut 36/36, contention
1/1 and 8/8, fuzz 200/200).

### Harness: Bank v3, live model, 3 runs

Model `meta/muse-ember-1.1` through an OpenAI-compatible router,
profile `smart`, 37 tasks × 3 runs, release code `5ad468d` (identical
to this tag except version strings). Hermes Agent ran the same tasks
and model with the protocol in `BENCHMARK-HERMES-ARM.md`.

| Kind | Tasks × runs | PrimeCortex pass | PrimeCortex steps | PrimeCortex tokens / task | PrimeCortex wall / task | Hermes pass | Hermes steps | Hermes wall / task |
|---|---|---|---|---|---|---|---|---|
| **All** | 37 × 3 | **111/111** | **5.60** | 53.0k | **8.2 s** | 111/111 | 5.32 | 25.0 s |
| artifact | 6 × 3 | 18/18 | **3.11** | 13.1k | 2.4 s | 18/18 | 3.56 | 11.1 s |
| browser | 13 × 3 | 39/39 | 7.26 | 75.1k | 15.1 s | 39/39 | **6.15** | 36.1 s |
| code | 7 × 3 | 21/21 | **5.62** | 56.1k | 6.3 s | 21/21 | 6.33 | 25.2 s |
| shell | 11 × 3 | 33/33 | 5.00 | 46.5k | 4.3 s | 33/33 | **4.64** | 19.3 s |

Hermes token counts were not recorded by the Hermes arm, so no token
comparison is claimed.

### Learning: persistent memory vs fresh, live model

Learning track: 3 task families × 4 instances, every instance run
twice (persist: one memory store across instances; fresh: a new store
per instance), steps of instances 2–4 compared with a two-sided
permutation test.

| Measurement | Persist | Fresh | Δ | p |
|---|---|---|---|---|
| This release, 3 passes (72 rows, 72/72 passed) | 6.37 steps | 7.41 steps | **−14.0 %** | 0.031 |
| Pooled, 9 passes on the last three release-candidate trees (216 rows, 216/216 passed) | 6.96 | 8.01 | **−13.1 %** | 0.0008 |
| …ci-test-command (pooled) | 5.78 | 7.04 | −17.9 % | < 0.001 |
| …archive-shop (pooled) | 8.74 | 9.96 | −12.3 % | 0.016 |
| …json-flag-cli (pooled) | 6.37 | 7.04 | −9.5 % | 0.082 |
| Tokens, instances 2–4 (pooled) | 54.8k | 63.9k | −14.3 % | — |
| Control: instance 1, before any memory exists (pooled) | 8.26 | 7.74 | +6.7 % | — |

The persist arm was faster in 9 of 9 passes; at instance 1, where
neither arm has memory yet, it was slightly slower, so the gain comes
from what was learned and not from arm luck.


## Where PrimeCortex is not ahead (1.0.0-rc.1)

Measured rows that are slower, tied at the ceiling, or not
proven — listed by name, never omitted.

<!-- RC1-GAPS -->

- **Browser steps:** 7.26 vs Hermes 6.15 on the 13 browser tasks
  (all pass on both). Switchable result shapes (T41: `lean`,
  `outline`, `+hint`) did not close the gap in a 4-way live matrix
  (full 8.18, lean 8.59, outline 8.72, lean+hint 8.36 steps); the
  default stays `full`.
- **Shell steps:** 5.00 vs Hermes 4.64.
- **Bank v3 is saturated:** both harnesses solve 111/111, so it shows
  efficiency, not capability on hard tasks. External hard benchmarks
  (Terminal-Bench, SWE-bench) are not yet measured for this release.
- **Learning is measured on PrimeCortex's own track only.** No
  external continual-learning benchmark (e.g. CL-Bench) and no
  same-model Hermes learning arm yet; `json-flag-cli` alone is not
  significant (p 0.082).
- **Lesson attribution:** helpful/harmful counters did not move in
  the bench stores of this release (no verdict reaches the store for
  tasks without an in-turn verification step), so lesson ranking runs
  on provenance and precision, not on measured utility.
- **Windows:** built and smoke-tested in CI only; the local Windows
  check covers the pure-Rust crates (`primecortex-db`,
  `primecortex-types`).


## History

Earlier rounds, pilots and verdict tables (T1A…T1J), moved
unchanged: [`docs/benchmarks/HISTORY.md`](benchmarks/HISTORY.md).
