//! `memory lessons` listing (T35 item 6): the lessons TABLE
//! across all scopes (id, scope, trigger, provenance,
//! injections, helpful/harmful, probation, text), with ExpeL
//! insights and kind=Lesson memory entries in their own
//! sections. `--scope GLOB` filters table lessons (exact scope
//! or structure/path match), `--json` emits machine-readable
//! output, `--limit N` caps each section. `--force` keeps the
//! pre-existing retention prune.

use super::*;

type Lesson = primecortex_memory::Lesson;

/// Provenance label for listings: `agent` (model-reported via
/// `memory.add`), `verified` (verified-outcome writer), or
/// `auto` (template/sub-trajectory miner).
pub(crate) fn provenance_label(lesson: &Lesson) -> &'static str {
    if lesson.provenance.agent_reported {
        "agent"
    } else if lesson.provenance.verified_outcome {
        "verified"
    } else {
        "auto"
    }
}

/// Table lessons matching the optional scope filter, in store
/// (id) order, capped at `limit`. A filter matches when it
/// equals the stored scope or the stored scope matches the
/// filter as a probe (structure fingerprints and path globs
/// use the store's own scope semantics).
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
    if flags.force {
        match store.prune_lessons() {
            Ok(removed) => println!("pruned {removed} lesson(s)"),
            Err(e) => println!("prune failed: {e}"),
        }
    }
    let limit = flags.limit.unwrap_or(20).min(100);
    let scope = flags.scope.as_deref();
    // T35: --prune-invalid deletes validator-failing rows
    // (pre-gate stores) before listing; text mode prints the
    // count, JSON reports the removed rows under
    // `pruned_invalid`/`pruned_invalid_count`.
    let pruned = if flags.prune_invalid {
        let removed = store
            .prune_invalid_lessons()
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        if !flags.json {
            println!("pruned {} invalid lesson(s)", removed.len());
        }
        removed
    } else {
        Vec::new()
    };
    if flags.json {
        let mut value = lessons_value(store, scope, limit)?;
        if flags.prune_invalid {
            value["pruned_invalid_count"] = serde_json::json!(pruned.len());
            value["pruned_invalid"] = serde_json::json!(
                pruned
                    .iter()
                    .map(|l| serde_json::json!({
                        "id": l.id,
                        "scope": l.scope_glob,
                        "trigger": l.trigger.as_str(),
                        "text": l.text,
                    }))
                    .collect::<Vec<_>>()
            );
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        print!("{}", render_lessons_text(store, scope, limit)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seeded_store() -> primecortex_memory::MemoryStore {
        let store = primecortex_memory::MemoryStore::in_memory().expect("store");
        let mut agent = Lesson::new(
            "When running this project's tests, use ./ci/test.sh --fast because \
             ci/test.sh sets PYTHONPATH so tests.dummy helper imports work here.",
            primecortex_memory::LessonProvenance::agent_reported("s1", "s1", 1_700_000_100),
        );
        agent.scope_glob = "fpws:60041afdde00bd92".to_owned();
        let agent_id = store.upsert_lesson(&agent).expect("agent lesson");
        store
            .record_injection_outcome(
                &agent_id,
                true,
                primecortex_memory::InjectionOutcome::Passed,
            )
            .expect("record");
        let mut auto = Lesson::new(
            "When the widget check in `crates/foo/widget.rs` fails, fix the cause \
             first and re-run its checks until they pass again today.",
            primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_200),
        );
        auto.scope_glob = "app/**".to_owned();
        store.upsert_lesson(&auto).expect("auto lesson");
        // Pre-T35 junk row (force bypasses the write validator):
        // listing must mark it invalid=true.
        let mut junk = Lesson::new(
            "fs.edit app/textutil.py \u{2192} ok: {\"bytes\":111,\"path\":\"app/textutil.py\"}",
            primecortex_memory::LessonProvenance::sub_trajectory("s1", "s1", 1_700_000_300),
        );
        junk.scope_glob = "app/**".to_owned();
        junk.force = true;
        store.upsert_lesson(&junk).expect("junk lesson");
        let insight = MemoryEntry::new(
            MemoryKind::Insight,
            "prefer structured output from the widget tool here".to_owned(),
        );
        store.upsert(&insight).expect("insight entry");
        let entry = MemoryEntry::new(
            MemoryKind::Lesson,
            "hand-written lesson entry about widgets and checks".to_owned(),
        );
        store.upsert(&entry).expect("lesson entry");
        store
    }

    #[test]
    fn listing_shows_table_fields_and_own_sections() {
        let store = seeded_store();
        let text = render_lessons_text(&store, None, 20).expect("render");
        assert!(text.contains("lessons:\n"), "{text}");
        assert!(
            text.contains(
                "scope=fpws:60041afdde00bd92 trigger=task_start provenance=agent \
                           injections=1 helpful=1 harmful=0 probation=true"
            ),
            "table fields: {text}"
        );
        assert!(text.contains("provenance=auto"), "auto label: {text}");
        assert!(text.contains("invalid=true"), "junk row marked: {text}");
        assert!(text.contains("insights (expeL):"), "{text}");
        assert!(text.contains("memory entries (kind=lesson):"), "{text}");
        assert!(text.contains("prefer structured output"), "{text}");
        assert!(text.contains("hand-written lesson entry"), "{text}");
    }

    #[test]
    fn scope_filter_and_json_are_truthful() {
        let store = seeded_store();
        let filtered =
            render_lessons_text(&store, Some("fpws:60041afdde00bd92"), 20).expect("render");
        assert!(filtered.contains("ci/test.sh --fast"), "{filtered}");
        assert!(
            !filtered.contains("crates/foo/widget.rs"),
            "other scope filtered out: {filtered}"
        );
        let value = lessons_value(&store, None, 20).expect("json");
        let lessons = value["lessons"].as_array().expect("lessons array");
        assert_eq!(lessons.len(), 3, "table rows: {value}");
        assert_eq!(
            lessons
                .iter()
                .filter(|l| l["invalid"].as_bool() == Some(true))
                .count(),
            1,
            "exactly the junk row is invalid: {value}"
        );
        assert_eq!(value["insights"].as_array().expect("insights").len(), 1);
        assert_eq!(
            value["lesson_entries"].as_array().expect("entries").len(),
            1
        );
        let total: i64 = lessons
            .iter()
            .map(|l| l["injections"].as_i64().unwrap_or(0))
            .sum();
        assert_eq!(total, 1, "injections come from the lessons table");
    }
}
