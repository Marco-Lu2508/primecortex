//! Candidate/rejected lesson views (T44): the contrast-gated
//! candidate rows and the rejected-lesson ledger listings,
//! split out of `memory_lessons` for the file-size cap.

use super::memory_lessons::{lessons_value, render_lessons_text};
use super::*;

/// Candidate lessons listing (`--candidates`, T44): auto rows
/// stored without contrast evidence — never injected.
pub(crate) fn render_candidates_text(
    store: &primecortex_memory::MemoryStore,
    limit: usize,
) -> anyhow::Result<String> {
    let candidates = store
        .candidate_lessons()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if candidates.is_empty() {
        return Ok("no candidate lessons stored".to_owned());
    }
    let mut out = String::from("candidate lessons:\n");
    for l in candidates.iter().take(limit) {
        out.push_str(&format!(
            "- [{}] scope={} trigger={}\n    {}\n",
            l.id,
            l.scope_glob,
            l.trigger.as_str(),
            l.text,
        ));
    }
    Ok(out)
}

/// Rejected-lesson ledger listing (`--rejected`, T44).
pub(crate) fn render_rejected_text(
    store: &primecortex_memory::MemoryStore,
    limit: usize,
) -> anyhow::Result<String> {
    let rows = store
        .all_rejected_lessons()
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if rows.is_empty() {
        return Ok("rejected-lesson ledger is empty".to_owned());
    }
    let mut out = String::from("rejected lessons:\n");
    for r in rows.iter().take(limit) {
        out.push_str(&format!(
            "- hash={} scope={} reason={} detail={} rejected_at={} hits={}\n",
            r.text_hash, r.scope_glob, r.reason, r.detail, r.rejected_at, r.hits,
        ));
    }
    Ok(out)
}

/// `primecortex memory lessons [--scope GLOB] [--json]
/// [--limit N] [--force] [--prune-invalid]`.
pub(crate) fn run_lessons(
    store: &primecortex_memory::MemoryStore,
    flags: &Flags,
) -> anyhow::Result<()> {
    if flags.cmd.force {
        match store.prune_lessons() {
            Ok(removed) => println!("pruned {removed} lesson(s)"),
            Err(e) => println!("prune failed: {e}"),
        }
    }
    let limit = flags.cmd.limit.unwrap_or(20).min(100);
    let scope = flags.cmd.scope.as_deref();
    // T52: --release-rejected <hash> drops one ledger row so the
    // text may be re-proposed (demotions also expire after 10
    // later sessions in scope — see `lesson_ledger`).
    if let Some(hash) = &flags.cmd.release_rejected {
        let scope_glob = scope.unwrap_or("");
        let released = store
            .ledger_release_by_hash(hash, scope_glob)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if flags.bench.json {
            println!(
                "{}",
                serde_json::json!({ "released": released, "text_hash": hash, "scope": scope_glob })
            );
        } else if released {
            println!("released ledger row {hash} (scope={scope_glob})");
        } else {
            println!("no ledger row for hash {hash} scope={scope_glob}");
        }
        return Ok(());
    }
    // T44: --rejected / --candidates are ledger/candidate views.
    if flags.cmd.rejected {
        if flags.bench.json {
            let rows = store
                .all_rejected_lessons()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let value = serde_json::json!({
                "rejected": rows.iter().map(|r| serde_json::json!({
                    "text_hash": r.text_hash,
                    "scope": r.scope_glob,
                    "reason": r.reason,
                    "detail": r.detail,
                    "rejected_at": r.rejected_at,
                    "hits": r.hits,
                })).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            print!("{}", render_rejected_text(store, limit)?);
        }
        return Ok(());
    }
    if flags.cmd.candidates {
        if flags.bench.json {
            let candidates = store
                .candidate_lessons()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let value = serde_json::json!({
                "candidates": candidates.iter().map(|l| serde_json::json!({
                    "id": l.id, "scope": l.scope_glob,
                    "trigger": l.trigger.as_str(), "text": l.text,
                    "structure": serde_json::to_value(&l.structure)
                        .unwrap_or(serde_json::Value::Null),
                })).collect::<Vec<_>>(),
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
        } else {
            print!("{}", render_candidates_text(store, limit)?);
        }
        return Ok(());
    }
    // T35: --prune-invalid deletes validator-failing rows
    // before listing (count printed / reported in JSON).
    let pruned = if flags.cmd.prune_invalid {
        let removed = store
            .prune_invalid_lessons()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !flags.bench.json {
            println!("pruned {} invalid lesson(s)", removed.len());
        }
        removed
    } else {
        Vec::new()
    };
    if flags.bench.json {
        let mut value = lessons_value(store, scope, limit)?;
        if flags.cmd.prune_invalid {
            value["pruned_invalid_count"] = serde_json::json!(pruned.len());
            let mut rows = Vec::new();
            for l in &pruned {
                rows.push(serde_json::json!({
                    "id": l.id, "scope": l.scope_glob,
                    "trigger": l.trigger.as_str(), "text": l.text,
                }));
            }
            value["pruned_invalid"] = serde_json::json!(rows);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!("{}", render_lessons_text(store, scope, limit)?);
    }
    Ok(())
}
