//! `bench harness` — neutral task-bank runner/report (T18).
//!
//! Default (neither `--fake` nor `--live`) is a fully offline fake
//! run. `--live` is guarded by
//! `primecortex_eval::harness_bench::resolve_mode`: it prints the
//! cost estimate first and exits 2 without `--i-understand-cost`
//! (or over an optional `--budget-usd` cap) having run nothing —
//! the provider is only built after the guard passes. Live rows
//! append to the spend ledger (`<bank>/results/spend.jsonl` by
//! default, JSONL of `BenchRow`s). `bench harness report` renders
//! the cross-harness markdown table from a results directory.

use super::*;

pub(crate) fn exit2(msg: &str) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(2);
}

pub(crate) fn bank_dir(flags: &Flags) -> PathBuf {
    if let Some(b) = &flags.bench.bank {
        return PathBuf::from(b);
    }
    PathBuf::from(cwd(flags)).join("bench").join("taskbank")
}

fn read_results_dir(dir: &Path) -> anyhow::Result<Vec<primecortex_eval::BenchRow>> {
    if !dir.is_dir() {
        exit2(&format!(
            "results directory {} does not exist (run `bench harness` first or pass --out DIR)",
            dir.display()
        ));
    }
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        exit2(&format!("no *.jsonl results in {}", dir.display()));
    }
    let mut rows = Vec::new();
    for file in &files {
        let text = std::fs::read_to_string(file)
            .map_err(|e| anyhow::anyhow!("{} unreadable: {e}", file.display()))?;
        for (i, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<primecortex_eval::BenchRow>(line) {
                Ok(row) => rows.push(row),
                Err(e) => exit2(&format!(
                    "{} line {} is not a BenchRow: {e}",
                    file.display(),
                    i + 1
                )),
            }
        }
    }
    Ok(rows)
}

fn append_rows_jsonl(path: &Path, rows: &[primecortex_eval::BenchRow]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut buf = String::new();
    for r in rows {
        buf.push_str(
            &serde_json::to_string(r)
                .map_err(|e| anyhow::anyhow!("serialize row {}: {e}", r.run_id))?,
        );
        buf.push('\n');
    }
    use std::io::Write as _;
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    f.write_all(buf.as_bytes())?;
    Ok(())
}

/// `primecortex bench harness [report] [...]` (args after `harness`).
pub(crate) async fn cmd_bench_harness(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let bank_path = bank_dir(&flags);
    let out_dir: PathBuf = flags
        .cmd
        .out
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| bank_path.join("results"));
    if flags.common.positional.first().map(String::as_str) == Some("report") {
        let rows = read_results_dir(&out_dir)?;
        print!("{}", primecortex_eval::render_report(&rows));
        return Ok(());
    }
    if !flags.common.positional.is_empty() {
        exit2(&format!(
            "bench harness: unexpected positional {:?} (usage: bench harness [report] [--bank DIR] [--out DIR] [--fake|--live --i-understand-cost --runs N [--budget-usd USD] [--spend-file PATH]] [--approval auto|deny] [--profile rich|smart|minimal|bash-only|plan] [--model M] [--provider P] [--learning])",
            flags.common.positional
        ));
    }
    let bank = match primecortex_eval::load_bank(&bank_path) {
        Ok(b) => b,
        Err(e) => exit2(&e),
    };
    // --learning (T30): run only the family tasks, persist vs
    // fresh arms, one pass per instance (runs are meaningless
    // there — instance order IS the repetition axis).
    let learning = flags.agent.learning;
    let family_task_count = bank.tasks.iter().filter(|t| !t.family.is_empty()).count();
    if learning {
        if flags.bench.runs.is_some_and(|r| r > 1) {
            exit2(
                "--learning runs each family instance once per arm; --runs > 1 is not supported with --learning",
            );
        }
        if family_task_count == 0 {
            exit2(
                "bench harness --learning: bank has no family tasks (declare family/instance in bank.toml)",
            );
        }
    }
    let scoped_task_count = if learning {
        family_task_count
    } else {
        bank.tasks.len()
    };
    let scoped_arms = if learning { 2 } else { 1 };
    let runs = flags.bench.runs.unwrap_or(1);
    if runs == 0 {
        exit2("--runs must be at least 1");
    }
    // --approval auto|deny (default auto): validated before any run.
    let approval = match flags.bench.approval.as_deref() {
        None => primecortex_eval::ApprovalPolicy::Auto,
        Some(raw) => match primecortex_eval::ApprovalPolicy::parse(raw) {
            Some(policy) => policy,
            None => exit2(&format!(
                "--approval {raw:?} is invalid (expected auto|deny)"
            )),
        },
    };
    // --profile (T28 bench honesty): validated like `run` (unknown
    // value = exit 2 with the supported list); default is the CLI
    // default Smart, so a default bench measures what users get.
    // Every row note stamps `profile=<name>`.
    let profile = profile_or_exit2(&flags);
    let spend_file: PathBuf = flags
        .bench
        .spend_file
        .as_ref()
        .map(PathBuf::from)
        .unwrap_or_else(|| bank_path.join("results").join("spend.jsonl"));
    let spend_rows = match primecortex_eval::read_spend_file(&spend_file) {
        Ok(r) => r,
        Err(e) => exit2(&e),
    };
    let summary = primecortex_eval::summarise_spend(&spend_rows);
    let cap = flags
        .bench
        .budget_usd
        .or_else(primecortex_eval::budget_cap_usd);
    let model_label = flags
        .common
        .model
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
        .unwrap_or_else(|| "unknown".to_owned());
    let mode = match primecortex_eval::resolve_mode(
        flags.common.fake,
        flags.bench.live,
        flags.bench.i_understand_cost,
        scoped_task_count,
        scoped_arms,
        runs,
        &model_label,
        flags.bench.price_input_per_1m,
        flags.bench.price_output_per_1m,
        summary.spent_usd,
        summary.unknown_rows,
        cap,
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };
    let (provider, arm, prices): (Arc<dyn Provider>, String, Option<(f64, f64)>) = match mode {
        primecortex_eval::BenchMode::Fake => (
            Arc::new(FakeProvider::text_only("ready")),
            "fake".to_owned(),
            None,
        ),
        primecortex_eval::BenchMode::Live => {
            // Estimate first (already guard-checked), then — and
            // only then — build the live provider via the shared
            // CLI provider builder.
            let prices = primecortex_eval::effective_prices(
                &model_label,
                flags.bench.price_input_per_1m,
                flags.bench.price_output_per_1m,
            );
            println!(
                "{}",
                primecortex_eval::format_estimate(
                    scoped_task_count,
                    scoped_arms,
                    runs,
                    &model_label,
                    prices,
                    summary.spent_usd,
                    summary.unknown_rows,
                    cap,
                )
            );
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            if provider.slug() == "fake" {
                exit2(
                    "live mode refused: the resolved provider is the offline fake \
                     (no live provider configured) — refusing to label fake rows live",
                );
            }
            (provider, "live".to_owned(), prices)
        }
    };
    let opts = primecortex_eval::RunBankOpts {
        harness: "primecortex".to_owned(),
        arm: arm.clone(),
        seed_base: 0,
        runs,
        prices,
        model: flags.common.model.clone(),
        approval,
        profile,
        data_dir: None,
    };
    // Bench-run browser cleanup (T28 F3): the runner closes per
    // task and at bank end; this guard covers panic unwinds.
    let _browser_guard = BrowserCleanupGuard;
    let rows = if learning {
        primecortex_eval::run_bank_learning(&bank, provider, &opts).await
    } else {
        primecortex_eval::run_bank(&bank, provider, &opts).await
    };
    primecortex_tools::close_all_browser_sessions().await;
    std::fs::create_dir_all(&out_dir)?;
    let results_path = out_dir.join("results.jsonl");
    append_rows_jsonl(&results_path, &rows)?;
    if arm == "live" {
        primecortex_eval::append_spend_rows(&spend_file, &rows)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let unknown = rows.iter().filter(|r| r.cost_usd.is_none()).count();
        if unknown > 0 {
            eprintln!(
                "warning: {unknown} live row(s) reported no usage/cost (cost_usd=null); \
                 counted as 0 in the spend ledger — unknown spend, not free spend"
            );
        }
        eprintln!("spend ledger appended: {}", spend_file.display());
    }
    for row in &rows {
        println!(
            "{} [{}] harness={} arm={} passed={} score={:.3} steps={:?} tokens={:?}/{:?} wall={}ms{}",
            row.task_id,
            row.kind,
            row.harness,
            row.arm,
            row.passed,
            row.score,
            row.steps,
            row.input_tokens,
            row.output_tokens,
            row.wall_ms,
            row.note
                .as_ref()
                .map_or_else(String::new, |n| format!(" note={n}")),
        );
    }
    println!("results: {}", results_path.display());
    print!("{}", primecortex_eval::render_report(&rows));
    if learning {
        print!("{}", primecortex_eval::render_learning_summary(&rows));
    }
    Ok(())
}
