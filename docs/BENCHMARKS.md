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
| Harness contract (offline) | `primecortex eval` (fake provider, deterministic scenarios in `primecortex-eval`) | Loop correctness, tool use, guardrails. **Not** model quality. |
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

Stand: 2026-12-09. Machine: shared Linux host (do not treat these as
reference-machine numbers until repeated on the reference machine).

### PrimeCortex (this repo)

| Metric | Value | Status | Method / note |
| --- | --- | --- | --- |
| Offline eval mean (fake scenarios) | — | nicht gemessen (run `primecortex eval`) | Deterministic fake-provider scenarios; exit 0 at mean ≥ 0.5 gate in the CLI. Record the actual mean here after a run. |
| Cold start (median of 5) | 9 ms | gemessen 2026-12-09 (debug) | `primecortex_eval::perf::measure_cold_start_median` (`primecortex repl`, EOF stdin) on the unoptimized debug binary (`cargo build -p primecortex-cli`, CARGO_PROFILE_DEV_DEBUG=0) — see Run log for all samples, date and environment. Budget < 100 ms. A release-profile number is still **nicht gemessen** (no release build in this wave). |
| Turn latency (fake, harness overhead) | — | nicht gemessen | `measure_latency`; excludes provider TTFT by construction. |
| Tokens / task (live model) | — | nicht gemessen | Needs an opt-in live run (Ember worker route); fake tokens are nominal. |
| Binary size (release, stripped) | — | nicht gemessen | CI artifact size once release builds exist. |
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

## Run log

Append one row per real measurement. Never edit a number in place;
add a new row instead.

| Date | Machine | Command | Result |
| --- | --- | --- | --- |
| 2026-12-09 | — | — | Template created; all values above honestly "nicht gemessen". First real rows land with the Phase-3 eval report. |
| 2026-12-09 | shared Linux host (`Linux 6.8.0-151-generic`, rustc 1.100.1, load ~4.2-4.7, 14 cores) | `cargo build -p primecortex-cli --bin primecortex` (debug profile, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_INCREMENTAL=0`), then a throwaway probe binary calling `primecortex_eval::perf::measure_cold_start` / `measure_cold_start_median(path, 5)` on `primecortex repl` with EOF stdin | Cold start, pass 1: samples 13, 8, 8, 10, 11 ms → **median 9 ms**. Pass 2 (warm page cache, same binary, same minute): 8, 8, 9, 9, 8 ms → median 8 ms. The table above cites pass 1. Debug profile only — **no release-profile number was measured** (release builds are out of scope for this wave); repeat on the reference machine before treating either pass as a budget proof. |
