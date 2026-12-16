//! `memory lessons` listing (T35): the lessons TABLE across
//! all scopes (id, scope, trigger, provenance, injections,
//! helpful/harmful, probation, text), ExpeL insights and
//! kind=Lesson entries in their own sections; `--scope`,
//! `--json`, `--limit`, `--force` prune, `--prune-invalid`.

use super::*;

type Lesson = primecortex_memory::Lesson;

/// Provenance label: `agent` / `verified` / `auto`.
pub(crate) fn provenance_label(lesson: &Lesson) -> &'static str {
    if lesson.provenance.agent_reported {
        "agent"
    } else if lesson.provenance.verified_outcome {
        "verified"
    } else {
        "auto"
    }
}

/// Table lessons matching the scope filter (exact or store
/// scope-match), in store order, capped at `limit`.
pub(crate) fn table_lessons(
    store: &primecortex_memory::MemoryStore,
    scope: Option<&str>,
    limit: usize,
) -> anyhow::Result<Vec<Lesson>> {
    let mut lessons = store.all_lessons().map_err(|e| anyhow::anyhow!("{e}"))?;
    if let Some(probe) = scope {
        lessons.retain(|l| {
            l.scope_glob == probe
                || primecortex_memory::lessons::scope_matches(&l.scope_glob, probe)
        });
    }
    lessons.truncate(limit);
    Ok(lessons)
}

fn entry_sections(
    store: &primecortex_memory::MemoryStore,
    limit: usize,
) -> anyhow::Result<(Vec<MemoryEntry>, Vec<MemoryEntry>)> {
    let recent = store
        .recent_entries(100)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let insights: Vec<MemoryEntry> = recent
        .iter()
        .filter(|e| e.kind == MemoryKind::Insight)
        .take(limit)
        .cloned()
        .collect();
    let entries: Vec<MemoryEntry> = recent
        .iter()
        .filter(|e| e.kind == MemoryKind::Lesson)
        .take(limit)
        .cloned()
        .collect();
    Ok((insights, entries))
}

/// Machine-readable listing (the `--json` payload).
pub(crate) fn lessons_value(
    store: &primecortex_memory::MemoryStore,
    scope: Option<&str>,
    limit: usize,
) -> anyhow::Result<serde_json::Value> {
    let lessons = table_lessons(store, scope, limit)?;
    let (insights, entries) = entry_sections(store, limit)?;
    Ok(serde_json::json!({
        "lessons": lessons.iter().map(|l| serde_json::json!({
            "id": l.id,
            "scope": l.scope_glob,
            "trigger": l.trigger.as_str(),
            "provenance": provenance_label(l),
            "agent_reported": l.provenance.agent_reported,
            "verified_outcome": l.provenance.verified_outcome,
            "injections": l.injections,
            "helpful": l.helpful,
            "harmful": l.harmful,
            "unhelpful_injections": l.unhelpful_injections,
            "utility": {
                "rendered": store.lesson_utility(&l.id).map(|u| u.rendered).unwrap_or(0),
                "followed": store.lesson_utility(&l.id).map(|u| u.followed).unwrap_or(0),
                "ignored": store.lesson_utility(&l.id).map(|u| u.ignored).unwrap_or(0),
                "ignore_rate": store.lesson_utility(&l.id).map(|u| u.ignore_rate()).unwrap_or(0.0),
                "utility_sum": store.lesson_utility(&l.id).map(|u| u.utility_sum).unwrap_or(0.0),
                "n": store.lesson_utility(&l.id).map(|u| u.n).unwrap_or(0),
            },
            "probation": l.probation,
            "quarantined": l.quarantined,
            "invalid": !primecortex_memory::lessons_quality::validate_lesson_text(&l.text).passed,
            "text": l.text,
        })).collect::<Vec<_>>(),
        "insights": insights.iter().map(|e| serde_json::json!({
            "id": e.id, "count": e.insight_count.unwrap_or(0), "text": e.text,
        })).collect::<Vec<_>>(),
        "lesson_entries": entries.iter().map(|e| serde_json::json!({
            "id": e.id, "text": e.text,
        })).collect::<Vec<_>>(),
    }))
}

/// Human-readable listing (see module docs for the format).
pub(crate) fn render_lessons_text(
    store: &primecortex_memory::MemoryStore,
    scope: Option<&str>,
    limit: usize,
) -> anyhow::Result<String> {
    let lessons = table_lessons(store, scope, limit)?;
    let (insights, entries) = entry_sections(store, limit)?;
    if lessons.is_empty() && insights.is_empty() && entries.is_empty() {
        return Ok("no lessons stored yet".to_owned());
    }
    let mut out = String::from("lessons:\n");
    if lessons.is_empty() {
        out.push_str("  (none)\n");
    }
    for l in &lessons {
        let scope = if l.scope_glob.is_empty() {
            "(global)"
        } else {
            l.scope_glob.as_str()
        };
        out.push_str(&format!(
            "- [{}] scope={scope} trigger={} provenance={} injections={} \
             helpful={} harmful={} probation={}",
            l.id,
            l.trigger.as_str(),
            provenance_label(l),
            l.injections,
            l.helpful,
            l.harmful,
            l.probation,
        ));
        if l.quarantined {
            out.push_str(" quarantined=true");
        }
        if l.is_demoted() {
            out.push_str(" demoted=true");
        }
        match store.lesson_utility(&l.id) {
            Ok(u) if u.rendered > 0 => out.push_str(&format!(
                " utility_rendered={} followed={} ignored={} ignore_rate={:.2} utility_sum={:.1} n={}",
                u.rendered, u.followed, u.ignored, u.ignore_rate(), u.utility_sum, u.n
            )),
            _ => {}
        }
        if !primecortex_memory::lessons_quality::validate_lesson_text(&l.text).passed {
            out.push_str(" invalid=true");
        }
        out.push('\n');
        for line in l.text.lines() {
            out.push_str(&format!("    {line}\n"));
        }
    }
    out.push_str("insights (expeL):\n");
    if insights.is_empty() {
        out.push_str("  (none)\n");
    }
    for e in &insights {
        out.push_str(&format!(
            "- {} [count={}] {}\n",
            e.id,
            e.insight_count.unwrap_or(0),
            e.text
        ));
    }
    out.push_str("memory entries (kind=lesson):\n");
    if entries.is_empty() {
        out.push_str("  (none)\n");
    }
    for e in &entries {
        out.push_str(&format!("- {}: {}\n", e.id, e.text));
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
