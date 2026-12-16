# cortexdb-bench — CortexDB vs SQLite matrix + torture suite (T1D)

Bench-only crate, **excluded from the product workspace** (own
`[workspace]` table here; `exclude = ["bench/cortexdb-bench"]` in the
root `Cargo.toml`). It path-depends on `../../crates/primecortex-db`
and is the only place `rusqlite` (bundled) may appear. It has its own
`Cargo.lock`. Never a product dependency.

## Run

```sh
source <host build-env script>   # pinned toolchain/target-dir wrapper, if present
cd bench/cortexdb-bench
cargo test --release
cargo run --release --bin cortexdb-bench -- --self-check
cargo run --release --bin cortexdb-bench            # full matrix -> results/bench.jsonl
cargo run --release --bin torture                   # all torture suites -> results/torture.jsonl
```

Notes:

- The matrix uses ≥3 interleaved repeats (ABAB…) per row, one untimed
  warmup round, matched durability pairs (CortexDB `Full` ↔ SQLite
  `synchronous=FULL`, `Normal` ↔ `NORMAL` with `flush()`/checkpoint
  inside the timed window). See `docs/benchmarks/HISTORY.md` (T1D section) for
  the measured tables transcribed from `results/*.jsonl`.
- `cortexdb-bench` re-execs itself as contention children
  (`CDB_BENCH_ROLE=inc`); `torture` children use `TORTURE_ROLE`.
- Seeds are fixed constants in `src/workload.rs` (`BENCH_SEED`,
  `TORTURE_SEED`) and recorded in the report.
- Scratch db dirs go to `std::env::temp_dir()` and are removed.
- Committed A/B results are compact per-row summaries only
  (`results/ab-*-summary.json`: row, size, engine, variant,
  arm → n, median/min/max ms/op, load1 range; produced by
  `scripts/ab.sh` directly, or by `scripts/summarize.py` from
  raw JSONL). Raw per-sample JSONL stays out of git — reproduce
  a round with `scripts/ab.sh <base-bin> <head-bin> <out> 3`
  on release binaries built at the SHAs named in
  `docs/benchmarks/HISTORY.md`. `results/bench.jsonl` and
  `results/torture.jsonl` stay committed as-is.
