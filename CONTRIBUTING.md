# Contributing

## Lint policy: no `unwrap`/`expect` in production code (T29)

`cargo clippy --workspace --all-targets -- -D warnings` is a merge
gate. Two clippy lints are denied workspace-wide
(`[workspace.lints.clippy]` in the root `Cargo.toml`, inherited by
every member crate through `[lints] workspace = true`):

- `clippy::unwrap_used = "deny"`
- `clippy::expect_used = "deny"`

Production code must not panic on recoverable failures. Replace
each site with non-panicking handling:

- **Poisoned mutexes** recover via
  `lock().unwrap_or_else(|e| e.into_inner())` — only where the
  guarded state stays structurally consistent when a thread
  panics mid-update (e.g. the eval trace recorder, whose state is
  only moved between fields). If the state could be left
  half-updated, propagate an error instead.
- **Serialization of plain data** maps into the crate/command
  error (`map_err` + `?`) where the caller returns a `Result`, or
  falls back to a visibly-broken placeholder (`"{}"`) where the
  signature returns a plain `String`/`Value`.
- **Invariant `expect`s** (checked `is_some`, just-inserted map
  entries) become pattern matches that bind the value directly
  (`if let Some(..)`, `Entry` API) — restructured, not silenced.

Tests may use `unwrap`/`expect`: `clippy.toml` sets
`allow-unwrap-in-tests` / `allow-expect-in-tests`
(the failure message is the diagnostic there).

File-level `#![allow(clippy::unwrap_used, clippy::expect_used)]`
is permitted **only** for:

- integration-test files under `crates/*/tests/` (clippy's
  allow-in-tests covers `#[test]` functions, not helper fns),
- test-support modules shared by integration tests
  (e.g. `crates/primecortex-cli/tests/common/`),
- examples and build scripts,

each with a one-line `// T29 lint policy: ...` reason comment.
Never add it to a production `src/` module to silence a new site.

The `clippy::panic` lint is intentionally **not** denied yet:
dozens of existing `unreachable!` match arms (provider wire
matches, tool dispatch) would need a redesign pass first. New
code should still avoid `panic!`/`unreachable!` in favour of the
handlers above.

A `test-support` Cargo feature on `primecortex-tools` (off by
default, no extra dependencies) exposes the fake-browser planting
helpers (`plant_fake_browser_for_tests`,
`fake_shared_lock_for_tests`, doc-hidden) so downstream crates'
tests can prove browser cleanup at command end without a real
Chromium. Production code must not enable it.

## Committed bench data

Raw per-sample JSONL from `bench/cortexdb-bench/scripts/ab.sh`
stays out of git. Commit only the compact per-row summary
(`row, size, engine, variant, arm → n, median, min, max, load1
range`) that `ab.sh` writes as `summary.json` (or
`scripts/summarize.py` produces from raw samples), and name the
base/head SHAs in `docs/benchmarks/HISTORY.md` so the round is
reproducible. `results/bench.jsonl` and `results/torture.jsonl`
are the deliberate exception and stay committed.
