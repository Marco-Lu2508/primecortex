# PrimeCortex benchmarks

Honest measurement log. Every number here is either **measured** (with
date, machine, method and command) or explicitly marked **nicht
gemessen** ("not measured"). There are no placeholder numbers and no
marketing claims: PrimeCortex is "better than Hermes / Prime /
Claude Code / Codex / pi" only on rows measured below with the same
model and the same tasks (Blueprint §2.8, §3 Phase 3).

The round-by-round history (T1A…T1J sections, pilots, verdict
tables) moved unchanged to [`docs/benchmarks/HISTORY.md`](benchmarks/HISTORY.md)
at 1.0.0-rc.1, and the 1.0.0-rc.1 release results moved there
at 1.0.0-rc.2; this file keeps the current methodology and the
1.0.0-rc.2 results.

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

### CL-Bench (continual-learning-bench)

External continual-learning benchmark, 4 non-Docker tasks:
`database_exploration`, `cohort_studies`, `exploitable_poker`,
`blind_spectrum_monitoring`. Each task runs stateless (fresh store
per episode) and stateful (one persistent store across the task's
episodes); the reported gain is stateful vs stateless. The `icl`
baseline runs the same model (`meta/muse-ember-1.1`) with
in-context episodes only and no persistent store, so the gain
isolates what the learning store carries across episodes from what
the prompt alone carries. The Docker tasks (`codebase_adaptation`,
`sales_prediction`) are not run here.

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


## Learning from chats (1.9.3, 2026-12-24)

PrimeCortex 1.9.3 (web API, as the app uses it) and Hermes Agent 1.1.0
(official image), both with `meta/muse-ember-1.1` at reasoning effort
`high`, on one 6-core machine. Each agent ran in a fresh container with
2 CPUs and 4 GB; its server was running before the first message.

**Learning:** 3 people, 5 chats each in which something can be learned,
then 5 new chats that need it, 3 repetitions (45 checks per row). Chats and
checks were fixed before the first run and are scored by code.

| Agent | Passed | Median time per check | Tokens per chat |
|---|---|---|---|
| PrimeCortex 1.9.3 | 45/45 | 3.3 s | 22,800 |
| Hermes, default settings | 32/45 | 8.1 s | 64,700 |
| Hermes, `memory.nudge_interval: 1` | 37/45 | 8.2 s | 60,800 |

Without the earlier chats PrimeCortex passed 4 and Hermes 3 of 15.
Fisher's exact test against the better Hermes row: p = 0.006. This treats
the checks as independent, which they are not quite, because 5 share one
memory. In 1 failure of the default row and 2 of the other, Hermes knew the
answer but wrote it into the wrong file; counted as passed, the rows are
33/45 and 39/45 (p = 0.03 against the latter). The third row ran after the
first two, not at the same time.

**Tasks:** 13 tasks of Bank v3 (browser, code, shell), 3 repetitions.

| Agent | Passed | Median time | Tokens per task |
|---|---|---|---|
| PrimeCortex 1.9.3 | 38/39 | 6.4 s | 60,400 |
| Hermes, default settings | 39/39 | 19.4 s | 66,300 |

Limits: we wrote the learning chats and the task bank. One model, one
machine, short chats. No other agent was tested, and the effect over weeks
was not measured. PrimeCortex makes more model calls per task (9.6 against
5.3).

## Results (1.0.0 — `f7b7a6b`)

### Harness bench (Bank v3, `smart` ×3, `meta/muse-ember-1.1`)

Raw JSONL: [`docs/benchmarks/v1.0.0/bank-v3-primecortex-f7b7a6b.jsonl`](benchmarks/v1.0.0/bank-v3-primecortex-f7b7a6b.jsonl) (`provider_slug: "openai-compatible"`, 0 leftover Chromium processes, 0 leftover profile dirs).

| Scope | Runs | Pass | Steps / task | Tokens / task | Wall / task |
|---|---:|---:|---:|---:|---:|
| **All (Bank v3)** | 111 | **111/111 (100.0%)** | **5.80** | **56.3k** | **10.37 s** |
| `artifact` | 18 | 18/18 | 3.94 | 21.1k | 5.48 s |
| `browser` | 39 | 39/39 | 6.85 | 70.7k | 16.01 s |
| `code` | 21 | 21/21 | 6.33 | 68.6k | 9.86 s |
| `shell` | 33 | 33/33 | 5.24 | 50.5k | 6.71 s |

*(Comparison baseline from `rc.1` Hermes arm on the same Bank v3 and model: `111/111`, `5.32` steps/task, `25.0 s/task` — `artifact 3.56`, `browser 6.15`, `code 6.33`, `shell 4.64`; Hermes token counts not reported.)*

### External continual learning: CL-Bench (`meta/muse-ember-1.1`, `default` schedule)

| Task | Binary | Stateless → Stateful (Gain) | Score | Tokens | Wall |
|---|---|---|---:|---:|---:|
| `database_exploration` (40 Q) | `f7b7a6b` (T63) | 8.13 → **21.40** (**+13.27**) | **0.5350** | **3.33M** | 37 min |
| `codebase_adaptation` (19 issues, Docker) | `f7b7a6b` (T63) | 12.63 → **14.63** (**+2.00**) | **0.7697** | 4.99M | 39 min |
| `codebase_adaptation` (19 issues, Docker) | `36b4dd5` (T61) | 13.10 → **14.70** (+1.60) | **0.7737** | **4.47M** | 45 min |
| `blind_spectrum_monitoring` (90 scans) | `f7b7a6b` (T63) | 19.75 → 39.53 (+19.78) | 0.4392 | **2.90M** | 15 min |
| `blind_spectrum_monitoring` (90 scans) | `0c0a933` (T62) | 19.72 → **44.65** (**+24.93**) | **0.4961** | 3.43M | 15 min |
| `sales_prediction` (12 inst, Docker) | `d2e4b9d` | 5.92 → **10.79** (+4.87) | **0.899** | **3.09M** | 27 min |

*(Previous `rc.2` / `T58`–`T59` tables kept below for full history.)*

## Results (1.0.0-rc.2)

<!-- RC2-RESULTS -->

All numbers below were measured by the orchestrator on the release
host (Intel Core Ultra 5 235U, 15 GB, Linux 6.8) and are reproducible
with the scripts named in the methodology. "×" = speed-up versus the
best SQLite configuration in the same run (higher is better). Raw
per-row artifacts live in [`docs/benchmarks/rc2/`](benchmarks/rc2/).

### CortexDB vs SQLite (T1J release tree `d32f94a`, unchanged in rc.2)

CortexDB source has not changed since `1.0.0-rc.1` (`d32f94a`; base
`a998bde`, 15 samples per arm, load1 1.13 / 2.26 / 3.35). Every
head-vs-base shift lies inside overlapping min–max ranges. Raw
summary: `bench/cortexdb-bench/results/ab-rc1-summary.json`.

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

**No row is slower than SQLite.** Fresh-store disk footprint: 0.26 MB
real disk (was 8.4 MB); torture ALL PASS on `d32f94a` (kill -9 50/50,
power-cut 36/36, contention 1/1 and 8/8, fuzz 200/200).

### Harness: Bank v3, live model, 3 runs (`8aaf68e`)

Model `meta/muse-ember-1.1` through LutzRouter, profile `smart`,
37 tasks × 3 runs, release code `8aaf68e` (code-identical to this tag
except version strings). Hermes Agent ran the same tasks and model
under `BENCHMARK-HERMES-ARM.md`.

| Kind | Tasks × runs | PrimeCortex pass | PrimeCortex steps | PrimeCortex tokens / task | PrimeCortex wall / task | Hermes pass | Hermes steps | Hermes wall / task |
|---|---|---|---|---|---|---|---|---|
| **All** | 37 × 3 | **111/111** | **5.54** | 52.5k | **11.0 s** | 111/111 | 5.32 | 25.0 s |
| artifact | 6 × 3 | 18/18 | **3.39** | 15.5k | 4.5 s | 18/18 | 3.56 | 11.1 s |
| browser | 13 × 3 | 39/39 | **6.69** (rc.1: 7.26) | 67.9k | **18.7 s** | 39/39 | **6.15** | 36.1 s |
| code | 7 × 3 | 21/21 | **6.05** | 63.0k | 10.5 s | 21/21 | 6.33 | 25.2 s |
| shell | 11 × 3 | 33/33 | 5.03 | 47.9k | 5.7 s | 33/33 | **4.64** | 19.3 s |

Hermes token counts were not reported by the Hermes arm.

### Learning: persistent memory vs fresh, live model (own bank)

Two-sided permutation test over instances 2–4 per single-binary pass
set (each binary tested separately; no cross-version p-values).

| Binary & pass set | Persist (steps) | Fresh (steps) | Δ steps | p (single binary) | Δ tokens |
|---|---|---|---|---|---|
| `8aaf68e` (this tree, 6 passes, 144/144) | 7.11 | 7.35 | −3.3 % | 0.558 | −2.8 % (56.4k vs 58.1k) |
| … `8aaf68e` passes 1–3 / 4–6 | — | — | −7.7 % / +1.1 % | 0.237 / — | — |
| `f60682a` (same learning code, pre-T59, 3 passes, 72/72) | 6.81 | 8.30 | **−17.9 %** | 0.039 | −22.1 % (54.4k vs 69.9k) |
| `5857828` (W6 T52, 6 passes, 144/144) | 6.67 | 7.57 | **−12.0 %** | 0.036 | — |
| `9820509` (W6 T51, 3 passes, 72/72) | 6.48 | 7.96 | **−18.6 %** | 0.023 | −23.8 % |

On `8aaf68e` (6 passes): per-family steps `archive-shop` 8.22 vs 8.83
(−6.9 %, p 0.295), `ci-test-command` 7.33 vs 7.11 (+3.1 %, p 0.832,
pulled up by passes 5–6 `memory.recall`/`memory.forget` loops of
13–18 steps), `json-flag-cli` 5.78 vs 6.11 (−5.5 %, p 0.396);
instance-1 control (no memory yet) 8.17 vs 7.06. On `f60682a`, T55
enabled live reflections on reasoning models for the first time
(`reflections+1` written, 0 `harmful` demotions).

### External continual learning: CL-Bench (`meta/muse-ember-1.1`)

Non-Docker tasks on `default` schedules, PrimeCortex (`profile=smart`,
feedback-carrying `--outcome unknown` verdicts + episodic exemplars +
sequence recency) vs CL-Bench's in-context-learning baseline (`icl`,
full history re-sent every turn).

| Task | PrimeCortex binary | PC stateless → stateful (gain) | PC tokens | ICL stateless → stateful (gain) | ICL tokens |
|---|---|---|---|---|---|
| `database_exploration` (40 Q) | `e16c162` (3 runs, T57) | 7.07→14.33 (+7.27) · 6.80→18.93 (+12.13) · 7.27→21.33 (+14.07); mean **+11.16** | 2.81–3.79M | 4.13→23.13 (+19.00) · 4.00→22.13 (+18.13); mean **+18.57** | 15.79–17.06M |
| `database_exploration` (40 Q) | `607daf5` (3 runs, T58) | 5.80→10.73 (+4.93) · 7.13→16.20 (+9.07, `R=0`) · 6.27→16.60 (+10.33, `R=4`); mean **+8.11** | 3.54–5.25M | (same ICL runs above) | 15.79–17.06M |
| `cohort_studies` (20 Q) | `e16c162` (1 run) | 0.25 → **0.76** (**+0.51**) | 6.57M | −3.94 → −4.81 (−0.87) | 1.82M |
| `exploitable_poker` (120 hands, 3 opponent types) | `607daf5` (1 run, `R=4`) | 98.6 → **314.0** (**+215.4**) · per-type 149.5 / 120.5 / 44.0 | **2.27M** | 13.9 → **786.0** (**+772.1**) · 780.5 / 4.0 / 1.5 | 23.00M |
| `exploitable_poker` (`R=0` ablation) | `607daf5` (1 run, `R=0`) | 176.1 → 66.0 (−110.1) · 28.5 / 22.5 / 15.0 | 2.47M | — | — |
| `blind_spectrum_monitoring` (90 scans, 3-stage drift) | `607daf5` (1 run) | 19.76 → 37.58 (+17.83) · stages [11.66, 13.58, 12.35] | 7.72M | 19.76 → **77.14** (**+57.38**) · stages [17.28, 30.00, 29.85] | **5.31M** |

## Where PrimeCortex is not ahead (1.0.0-rc.2)

<!-- RC2-GAPS -->

- **Browser steps (Bank v3):** **6.69** vs Hermes **6.15** on the
  13 browser tasks (39/39 pass on both; gap halved from +1.11 in rc.1
  to **+0.54**, wall time 18.7 s vs 36.1 s). Remaining gap concentrates
  on `browser-iframe-note` (9.0 vs 4.7), `browser-slow-notice` (8.7 vs
  5.7) and `browser-consent-notice` (6.7 vs 4.7), where the model
  still emits suffixed nested keys (`textunique`, `kind trend`,
  `ms_duration`) inside `browser.run`/`browser.cua` action objects.
- **Shell steps (Bank v3):** 5.03 vs Hermes 4.64.
- **Own learning track on `8aaf68e`:** 6-pass delta **−3.3 % (p = 0.558)**
  was not significant (unlike `f60682a` −17.9 % p 0.039 and `5857828`
  −12.0 % p 0.036): T59 sped up `fresh` on `archive-shop`, and
  `ci-test-command` passes 5–6 hit 13–18-step `memory.recall`/
  `memory.forget` loops in the persist arm.
- **CL-Bench gaps:**
  - `database_exploration` (+8.11 to +11.16 vs ICL +18.57, using ~1/5
    the tokens) and `exploitable_poker` (+215.4 vs ICL +772.1, beating
    ICL on opponent types B and C at ~1/10 the tokens) remain behind
    ICL's raw-context exploitation.
  - `blind_spectrum_monitoring`: +17.83 vs ICL +57.38 (and 7.72M vs
    5.31M tokens). PrimeCortex lacks a cumulative cross-session state
    map (90-scan entity tracking); `session.search` burned up to 290k
    input tokens per turn for truncated snippets, and `episode.attempt`
    cuts JSON answers at 600 chars.
  - Docker-based CL-Bench tasks (`codebase_adaptation`,
    `sales_prediction`) could not run (no Docker daemon on host).
  - No same-model Hermes CL-Bench arm yet (Hermes CLI requires an
    isolated container or profile not yet provisioned).
- **Deferred structural review findings:** 3 architecture-only items
  (`A17`, `A18`, `A21` in core), `C17` (web multi-user RBAC) and the
  `WEB-10` provider-client redirect resolver remain deferred; all
  critical/high/medium/low bugs are fixed.
- **Windows:** built and smoke-tested in CI only; local `WINCHECK`
  covers the pure-Rust crates (`primecortex-db`, `primecortex-types`).

## History

Earlier rounds, pilots and verdict tables (T1A…T1J), moved
unchanged: [`docs/benchmarks/HISTORY.md`](benchmarks/HISTORY.md).