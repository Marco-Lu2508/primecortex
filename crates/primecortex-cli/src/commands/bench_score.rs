//! `bench score` — score an existing post-run workspace with
//! exactly the runner's check code (T30 item 4), so the manual
//! arm is scored identically to the PrimeCortex arm.
//!
//! Usage: `primecortex bench score --bank DIR --task ID
//! --workspace DIR [--seed N] [--tools a,b,c] [--json]`.
//! Exit 0 whenever scoring ran (pass OR fail — the report carries
//! `passed`); exit 2 on usage errors (missing flags, unknown
//! task, missing workspace). Scoring runs on a temp copy with
//! pristine-restore applied there; the given workspace is never
//! mutated. See `primecortex_eval::harness_bench::scoring` for
//! the tool-name mapping table.

use super::*;

/// `primecortex bench score [...]` (args after `score`).
pub(crate) fn cmd_bench_score(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.common.help {
        println!(
            "usage: bench score --bank DIR --task ID --workspace DIR [--seed N] \
             [--tools a,b,c] [--json]   \
             (score a post-run workspace with the runner's checks; exit 0 when scored)"
        );
        return Ok(());
    }
    if !flags.common.positional.is_empty() {
        exit2(&format!(
            "bench score: unexpected positional {:?} (usage: bench score --bank DIR \
             --task ID --workspace DIR [--seed N] [--tools a,b,c] [--json])",
            flags.common.positional
        ));
    }
    let Some(task_id) = flags.bench.task.clone() else {
        exit2("bench score: --task ID is required");
    };
    let Some(workspace) = flags.bench.workspace.clone() else {
        exit2("bench score: --workspace DIR is required");
    };
    let bank_path = bank_dir(&flags);
    let bank = match primecortex_eval::load_bank(&bank_path) {
        Ok(b) => b,
        Err(e) => exit2(&e),
    };
    let tools_raw: Vec<String> = flags
        .bench
        .tools
        .as_deref()
        .map(|t| {
            t.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let report = match primecortex_eval::score_workspace(
        &bank,
        &task_id,
        &PathBuf::from(&workspace),
        flags.bench.seed.unwrap_or(0),
        &tools_raw,
    ) {
        Ok(r) => r,
        Err(e) => exit2(&e),
    };
    if flags.bench.json {
        println!(
            "{}",
            serde_json::to_string(&report)
                .map_err(|e| anyhow::anyhow!("serialize score report: {e}"))?
        );
    } else {
        print!("{}", primecortex_eval::format_score_human(&report));
    }
    Ok(())
}
