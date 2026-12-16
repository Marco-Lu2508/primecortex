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
            "injectable": l.injectable,
            "invalid": !primecortex_memory::lessons_quality::validate_lesson_text(&l.text).passed,
            "text": l.text,
            "structure": serde_json::json!({
                "situation": l.structure.situation,
                "action": l.structure.action,
                "why": l.structure.why,
                "evidence": serde_json::to_value(&l.structure.evidence).unwrap_or(serde_json::Value::Null),
                "contrast": l.structure.contrast,
            }),
            "evidence_rows": store.lesson_evidence(&l.id).map(|rows| rows.len()).unwrap_or(0),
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
        if !l.injectable {
            out.push_str(" candidate=true");
        }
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
        if !l.structure.is_empty() {
            out.push_str(&format!(
                "    [structure] situation={} action={} why={} evidence={:?} contrast={:?}\n",
                l.structure.situation,
                l.structure.action,
                l.structure.why,
                l.structure.evidence,
                l.structure.contrast,
            ));
        }
        let evidence_rows = store
            .lesson_evidence(&l.id)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !evidence_rows.is_empty() {
            out.push_str(&format!("    [evidence] {} row(s)\n", evidence_rows.len()));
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

pub(crate) use super::memory_lessons_views::run_lessons;
