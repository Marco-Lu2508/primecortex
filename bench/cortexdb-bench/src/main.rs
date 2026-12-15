//! `cortexdb-bench` binary: CortexDB vs SQLite matrix (WAVE3 T1D).
//!
//! Usage (from this crate's directory):
//!   cargo run --release --bin cortexdb-bench [-- --out results/bench.jsonl]
//!   cargo run --release --bin cortexdb-bench -- --self-check
//!
//! With `CDB_BENCH_ROLE=inc` in the environment this process acts as
//! a contention child instead (see `bench_contention`).

use std::path::PathBuf;
use std::process::ExitCode;

use cortexdb_bench::ctx::Ctx;
use cortexdb_bench::ctx::append_jsonl;
use cortexdb_bench::metrics::load1;
use cortexdb_bench::{
    BenchResult, bench_contention, bench_fts, bench_open, bench_read, bench_scan, bench_single,
    selfcheck,
};
use serde_json::json;

fn main() -> ExitCode {
    // Contention children: env-var role dispatch before anything else.
    if let Some(result) = bench_contention::child_main() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("contention child failed: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cortexdb-bench failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> BenchResult<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let self_check = args.iter().any(|a| a == "--self-check");
    let mut out: Option<PathBuf> = None;
    let mut only: Option<String> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out" => out = iter.next().map(PathBuf::from),
            "--only" => only = iter.next().map(|s| s.to_string()),
            "--self-check" => {}
            other => {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(format!(
                    "unknown argument {other} (usage: --self-check | --out PATH | --only GROUP)"
                )));
            }
        }
    }
    let base = std::env::temp_dir().join(format!("cortexdb-bench-{}", std::process::id()));
    if self_check {
        let inner = base.join("selfcheck");
        std::fs::create_dir_all(&inner)?;
        let result = selfcheck::run(&inner);
        let _ = std::fs::remove_dir_all(&base);
        return result;
    }
    let out_path = out.unwrap_or_else(|| PathBuf::from("results/bench.jsonl"));
    let _ = std::fs::remove_file(&out_path);
    append_jsonl(&out_path, &meta_line())?;
    let mut ctx = Ctx::new(&base)?;
    match only.as_deref() {
        None => {
            bench_single::run(&mut ctx)?;
            bench_read::run(&mut ctx)?;
            bench_fts::run(&mut ctx)?;
            bench_open::run(&mut ctx)?;
            bench_contention::run(&mut ctx)?;
        }
        Some("single") => bench_single::run_single(&mut ctx)?,
        Some("bulk") => bench_single::run_bulk_only(&mut ctx)?,
        Some("gets") => bench_read::run_gets(&mut ctx)?,
        Some("scan") => bench_scan::run(&mut ctx)?,
        Some("fts") => bench_fts::run(&mut ctx)?,
        Some("open") => bench_open::run(&mut ctx)?,
        Some("contention") => bench_contention::run(&mut ctx)?,
        Some(other) => {
            return Err(Box::<dyn std::error::Error + Send + Sync>::from(format!(
                "unknown --only group {other} (single|bulk|gets|scan|fts|open|contention)"
            )));
        }
    }
    for row in &ctx.rows {
        append_jsonl(&out_path, &row.to_json())?;
    }
    println!(
        "wrote {} rows to {} (load1 at end {:.2})",
        ctx.rows.len(),
        out_path.display(),
        load1()
    );
    ctx.cleanup();
    Ok(())
}

fn meta_line() -> serde_json::Value {
    let osrelease = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let cpu = std::fs::read_to_string("/proc/cpuinfo")
        .unwrap_or_default()
        .lines()
        .find(|l| l.starts_with("model name"))
        .map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    json!({
        "meta": true,
        "bench": "cortexdb-vs-sqlite",
        "git_sha": std::env::var("CDB_BENCH_GIT_SHA").unwrap_or_else(|_| "unknown".to_string()),
        "kernel": format!("Linux {osrelease} x86_64"),
        "cpu": cpu,
        "load1_at_start": load1(),
        "warmup": "one untimed warmup round per engine; OS page cache warm; caches as opened",
        "repeats": ">=3 interleaved ABAB per row; medians in docs/BENCHMARKS.md",
        "cpu_ticks_hz_assumed": 100,
        "rss_note": "vmhwm_kb is peak RSS so far (Linux VmHWM), cumulative within the process",
    })
}
