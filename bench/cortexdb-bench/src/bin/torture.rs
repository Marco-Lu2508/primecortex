//! `torture` binary: kill -9 loop, IoHook power-cut, multi-process
//! contention and fuzzed recovery suites (WAVE3 T1D item 5).
//!
//! Usage (from this crate's directory):
//!   cargo run --release --bin torture [-- --out results/torture.jsonl]
//!   cargo run --release --bin torture -- kill9

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cortexdb_bench::BenchResult;
use cortexdb_bench::ctx::append_jsonl;
use cortexdb_bench::torture::{self, FUZZ_CASES, KILL9_ROUNDS, POWER_K};
use cortexdb_bench::workload::TORTURE_SEED;
use serde_json::json;

fn main() -> ExitCode {
    if let Some(result) = torture::child_main() {
        return match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("torture child failed: {e}");
                ExitCode::FAILURE
            }
        };
    }
    match real_main() {
        Ok(ok) => {
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(e) => {
            eprintln!("torture failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> BenchResult<bool> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut suite = "all".to_string();
    let mut out: Option<PathBuf> = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--out" => out = iter.next().map(PathBuf::from),
            "kill9" | "powercut" | "contention" | "contention8" | "fuzz" | "all" => {
                suite = arg.clone()
            }
            other => {
                return Err(Box::<dyn std::error::Error + Send + Sync>::from(format!(
                    "unknown argument {other} (usage: [kill9|powercut|contention|fuzz|all] [--out PATH])"
                )));
            }
        }
    }
    let out_path = out.unwrap_or_else(|| PathBuf::from("results/torture.jsonl"));
    let base = std::env::temp_dir().join(format!("cortexdb-torture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base)?;
    append_jsonl(
        &out_path,
        &json!({
            "meta": true,
            "suite_run": suite,
            "torture_seed": format!("{TORTURE_SEED:#x}"),
            "rounds": {"kill9": KILL9_ROUNDS, "powercut_trials_per_kind_K": POWER_K, "fuzz_cases": FUZZ_CASES},
        }),
    )?;
    let mut all_passed = true;
    let mut run_one = |name: &str, summary: BenchResult<serde_json::Value>| -> BenchResult<()> {
        let value = summary?;
        let passed = value.get("passed").and_then(|v| v.as_u64()).unwrap_or(0);
        let total = value
            .get("rounds")
            .or_else(|| value.get("trials"))
            .or_else(|| value.get("cases"))
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        println!("{name}: passed {passed}/{total}");
        if passed != total {
            all_passed = false;
        }
        append_jsonl(&out_path, &value)
    };
    if suite == "all" || suite == "kill9" {
        run_one("kill9", torture::kill9::run(&base))?;
    }
    if suite == "all" || suite == "powercut" {
        run_one("powercut", torture::powercut::run(&base))?;
    }
    if suite == "all" || suite == "contention" {
        run_one("contention", torture::contention::run(&base))?;
    }
    if suite == "all" || suite == "contention8" {
        run_one("contention8", torture::contention8::run(&base))?;
    }
    if suite == "all" || suite == "fuzz" {
        run_one("fuzz", torture::fuzz::run(&base))?;
    }
    let _ = std::fs::remove_dir_all(&base);
    let _ = Path::new("");
    println!(
        "torture {} -> {}",
        suite,
        if all_passed {
            "ALL PASS"
        } else {
            "FAILURES (see JSONL)"
        }
    );
    Ok(all_passed)
}
