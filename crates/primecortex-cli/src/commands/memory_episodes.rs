//! `memory episodes` listing (T57): workspace-scope episodes
//! from the episodes table, `--json` / `--limit` supported.

use super::*;

/// Run `primecortex memory episodes [--json] [--limit N]`.
pub(crate) fn run_episodes(
    store: &primecortex_memory::MemoryStore,
    flags: &Flags,
) -> anyhow::Result<()> {
    let json = flags.bench.json;
    let limit = flags.cmd.limit.unwrap_or(50);
    let cwd = cwd(flags);
    let mut rows = store.all_episodes(&cwd)?;
    rows.truncate(limit);
    if json {
        let value = serde_json::json!({
            "episodes": rows.iter().map(|e| serde_json::json!({
                "session_id": e.session_id,
                "workspace_scope": e.workspace_scope,
                "request": e.request,
                "attempt": e.attempt,
                "outcome": e.outcome.as_str(),
                "judged": e.judged,
                "feedback": e.feedback,
                "recorded_at": e.recorded_at,
            })).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("no episodes stored yet");
        return Ok(());
    }
    println!("episodes ({}):", rows.len());
    for e in &rows {
        println!(
            "- [{}] outcome={} judged={:?} session={}\n    request: {}\n    attempt: {}\n    feedback: {}",
            e.recorded_at,
            e.outcome.as_str(),
            e.judged,
            e.session_id,
            e.request.replace('\n', " / "),
            e.attempt.replace('\n', " / "),
            e.feedback.replace('\n', " / "),
        );
    }
    Ok(())
}
