//! `bench serve-fixtures` — the single fixture server for both
//! bench arms (T30): serves one bank task's `site/` (static
//! files, declarative POST routes and delays from
//! `site/routes.toml`) on loopback and prints the entry URL.
//! The PrimeCortex runner uses the same server code in-process
//! (`primecortex_eval::serve_task_fixtures`), so the Hermes arm
//! and the PrimeCortex arm see byte-identical sites.
//!
//! Usage: `primecortex bench serve-fixtures --bank DIR --task ID
//! [--port N] [--seed N]`. Prints exactly one machine-readable
//! line to stdout (`url=… task=… seed=…`); the per-seed
//! confirmation code goes to stderr labelled operator-only (it
//! is the scoring key for form tasks — the agent must read it
//! from the served page). Parking: the process serves until
//! stopped (Ctrl-C / SIGTERM from the operator).

use super::*;

/// `primecortex bench serve-fixtures [...]` (args after
/// `serve-fixtures`).
pub(crate) fn cmd_bench_serve_fixtures(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    if flags.common.help {
        println!(
            "usage: bench serve-fixtures --bank DIR --task ID [--port N] [--seed N]   \
             (serve one bank task's site/ on 127.0.0.1; prints url=…; stop with Ctrl-C)"
        );
        return Ok(());
    }
    if !flags.common.positional.is_empty() {
        exit2(&format!(
            "bench serve-fixtures: unexpected positional {:?} (usage: bench serve-fixtures \
             --bank DIR --task ID [--port N] [--seed N])",
            flags.common.positional
        ));
    }
    let Some(task_id) = flags.bench.task.clone() else {
        exit2("bench serve-fixtures: --task ID is required");
    };
    let bank_path = bank_dir(&flags);
    let bank = match primecortex_eval::load_bank(&bank_path) {
        Ok(b) => b,
        Err(e) => exit2(&e),
    };
    let port = flags.web.port.unwrap_or(0);
    let seed = flags.bench.seed.unwrap_or(0);
    let (_server, url) = match primecortex_eval::serve_task_fixtures(&bank, &task_id, port, seed) {
        Ok(pair) => pair,
        Err(e) => exit2(&e),
    };
    println!("url={url} task={task_id} seed={seed}");
    eprintln!(
        "serve-fixtures: serving task {task_id} at {url} (operator-only: \
         confirmation code for seed {seed} is {})",
        primecortex_eval::confirmation_code(seed)
    );
    // Park until stopped: the FixtureServer thread answers
    // requests; dropping `_server` (process exit) stops it.
    loop {
        std::thread::park();
    }
}
