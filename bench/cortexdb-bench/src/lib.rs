//! Shared library for the `cortexdb-bench` and `torture` binaries:
//! seeded PRNG, deterministic workload generators, timing/metric
//! helpers, CortexDB/SQLite adapters, bench rows and torture suites.
//! This crate is excluded from the product workspace (see `Cargo.toml`).

pub mod bench_contention;
pub mod bench_fts;
pub mod bench_open;
pub mod bench_read;
pub mod bench_scan;
pub mod bench_single;
pub mod cortex;
pub mod ctx;
pub mod metrics;
pub mod prng;
pub mod selfcheck;
pub mod sqlite_side;
pub mod torture;
pub mod workload;

/// Error type for bench/torture internals (boxed std errors plus the
/// two engines' error types, converted with `?`).
pub type BenchError = Box<dyn std::error::Error + Send + Sync>;

/// Result alias used throughout this crate.
pub type BenchResult<T> = Result<T, BenchError>;

/// Wrap any error into [`BenchResult`]'s error type.
pub fn err<E: std::error::Error + Send + Sync + 'static>(e: E) -> BenchError {
    Box::new(e)
}
