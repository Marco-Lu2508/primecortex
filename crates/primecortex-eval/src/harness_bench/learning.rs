//! Learning-effect track for the neutral bank (T30):
//! `primecortex bench harness --learning`.
//!
//! Tasks declare a `family` + `instance` in `bank.toml`: instances
//! of one family share one hidden structure (discoverable only by
//! exploration or failure) with different answers per instance.
//! Two arms run every family in instance order:
//!
//! - **persist**: all instances share ONE data dir, so the memory
//!   store (lessons), session store (reflections) and playbook
//!   state carry across instances;
//! - **fresh**: each instance gets a brand-new data dir (the
//!   ablation — same tasks, no carry-over).
//!
//! Rows are relabelled `arm=persist|fresh` and their notes stamp
//! `family=…; instance=…; lessons+<n>; reflections+<n>; playbook+<n>`
//! (all-scope store-count deltas during the instance — T32 honest
//! counter; earlier waves reported `lessons+0` unconditionally,
//! see `docs/BENCHMARKS.md`).
//! [`render_learning_summary`] reports, per family and arm,
//! instance 1 vs instances 2..N means for steps/tokens/pass; the
//! learning effect is the persist arm's step/token reduction on
//! instances 2..N relative to the fresh arm. Fake arms attach the
//! stores read-side only (see `runner`): the offline track proves
//! the plumbing, the live track exercises real post-turn learning.

use super::bank::{HarnessBank, HarnessTask};
use super::runner::{RunBankOpts, run_bank};
use super::schema::BenchRow;
use primecortex_provider::Provider;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// One learning arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LearningArm {
    /// One shared data dir per family across instances.
    Persist,
    /// A fresh data dir per instance.
    Fresh,
}

impl LearningArm {
    /// Stable row label (`persist` | `fresh`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Persist => "persist",
            Self::Fresh => "fresh",
        }
    }
}

static LEARNING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Tasks of one family, sorted by instance number.
fn family_tasks<'a>(bank: &'a HarnessBank, family: &str) -> Vec<&'a HarnessTask> {
    let mut tasks: Vec<&HarnessTask> = bank.tasks.iter().filter(|t| t.family == family).collect();
    tasks.sort_by_key(|t| t.instance);
    tasks
}

/// Sorted distinct family ids present in the bank.
#[must_use]
pub fn learning_families(bank: &HarnessBank) -> Vec<String> {
    let mut families: Vec<String> = bank
        .tasks
        .iter()
        .map(|t| t.family.clone())
        .filter(|f| !f.is_empty())
        .collect();
    families.sort();
    families.dedup();
    families
}

/// Honest store counts for one data dir (T32 item 1): lessons in
/// **all scopes**, reflections, playbook entries — the deltas the
/// row note stamps. The writer opens `<dir>/memory.db`, which
/// lands on disk as the `memory.db.cdb` directory (same rule for
/// `sessions.db.cdb`); the old counter stat'ed `memory.db` (never
/// exists) and counted only the global scope, so it reported 0
/// unconditionally. Missing stores count 0 and are never created
/// by counting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct StoreCounts {
    lessons: i64,
    reflections: i64,
    playbook: i64,
}

fn store_counts(data_dir: &Path) -> StoreCounts {
    let mut counts = StoreCounts::default();
    if data_dir.join("memory.db.cdb").exists()
        && let Ok(store) = primecortex_memory::MemoryStore::open(data_dir.join("memory.db"))
    {
        counts.lessons = store.count_lessons().map_or(0, |n| n as i64);
        counts.playbook = primecortex_memory::load_playbook(&store).map_or(0, |v| v.len() as i64);
    }
    if data_dir.join("sessions.db.cdb").exists()
        && let Ok(sessions) = primecortex_core::SessionStore::open(data_dir.join("sessions.db"))
    {
        counts.reflections = sessions.count_reflections().map_or(0, |n| n as i64);
    }
    counts
}

/// Run the learning track: every family × both arms, instances in
/// order. Non-family tasks are skipped (the normal `run_bank`
/// path covers them). Scratch data dirs are removed afterwards;
/// only the rows are durable.
pub async fn run_bank_learning(
    bank: &HarnessBank,
    provider: Arc<dyn Provider>,
    opts: &RunBankOpts,
) -> Vec<BenchRow> {
    let seq = LEARNING_SEQ.fetch_add(1, Ordering::Relaxed);
    // PROV-14: fresh private random-suffix scratch (stale lessons
    // from a killed run can never contaminate an arm).
    let scratch = crate::scenario::fresh_temp_dir(&format!(
        "pc-harness-learning-{}-{seq}",
        std::process::id()
    ))
    .unwrap_or_else(|| {
        std::env::temp_dir().join(format!("pc-harness-learning-{}-{seq}", std::process::id()))
    });
    let mut rows = Vec::new();
    for family in learning_families(bank) {
        for arm in [LearningArm::Persist, LearningArm::Fresh] {
            let persist_dir = scratch.join(&family).join("persist");
            for task in family_tasks(bank, &family) {
                let data_dir = match arm {
                    LearningArm::Persist => persist_dir.clone(),
                    LearningArm::Fresh => scratch
                        .join(&family)
                        .join("fresh")
                        .join(format!("instance-{}", task.instance)),
                };
                let before = store_counts(&data_dir);
                let single = HarnessBank {
                    version: bank.version,
                    name: bank.name.clone(),
                    root: bank.root.clone(),
                    tasks: vec![task.clone()],
                };
                let mut one_opts = opts.clone();
                // PROV-20: honour the caller's runs (never silently
                // override to 1) and stamp the effective count.
                one_opts.runs = opts.runs.max(1);
                one_opts.data_dir = Some(data_dir.clone());
                let mut produced = run_bank(&single, Arc::clone(&provider), &one_opts).await;
                let after = store_counts(&data_dir);
                let delta = after.lessons - before.lessons;
                let reflections_delta = after.reflections - before.reflections;
                let playbook_delta = after.playbook - before.playbook;
                for row in &mut produced {
                    let mode = row.arm.clone();
                    row.arm = arm.as_str().to_owned();
                    let stamp = format!(
                        "family={family}; instance={}; arm_mode={mode}; lessons+{delta}; \
                         reflections+{reflections_delta}; playbook+{playbook_delta}; runs={}",
                        task.instance, one_opts.runs
                    );
                    row.note = Some(match &row.note {
                        Some(existing) => format!("{stamp}; {existing}"),
                        None => stamp,
                    });
                    rows.push(row.clone());
                }
            }
        }
    }
    let _ = std::fs::remove_dir_all(&scratch);
    rows
}

/// Per-family learning summary: instance 1 vs instances 2..N means
/// (steps, total tokens, pass count) per arm, plus the learning
/// effect — the persist arm's step/token change on instances
/// 2..N relative to the fresh arm, as a percentage (negative =
/// persist cheaper). Missing data renders `—`, never estimated.
#[must_use]
pub fn render_learning_summary(rows: &[BenchRow]) -> String {
    let mut families: BTreeMap<String, Vec<&BenchRow>> = BTreeMap::new();
    for row in rows {
        if let Some(family) = note_field(row, "family=") {
            families.entry(family).or_default().push(row);
        }
    }
    if families.is_empty() {
        return "No learning-track rows (no family= stamps). Run with --learning.\n".to_owned();
    }
    let mut out = String::from(
        "## Learning-effect summary\n\n\
         Per family and arm: instance 1 vs instances 2..N (mean). \
         Learning effect = persist 2..N vs fresh 2..N (negative % = persist cheaper).\n\n",
    );
    // PROV-20 coverage disclosure: rows reporting only one token
    // side have no total and are excluded from token means.
    let partial_rows = rows
        .iter()
        .filter(|r| r.input_tokens.is_none() != r.output_tokens.is_none())
        .count();
    if partial_rows > 0 {
        out.push_str(&format!(
            "Token coverage: {partial_rows} row(s) reported only one token side; \
             their token totals are unknown (excluded, never counted as the reported side alone).\n\n"
        ));
    }
    for (family, members) in &families {
        out.push_str(&format!("### Family `{family}`\n\n"));
        out.push_str(
            "| Arm | Instance | Steps (mean) | Tokens (mean) | Passed |\n\
             | --- | --- | --- | --- | --- |\n",
        );
        let mut arm_means: BTreeMap<&str, (Option<f64>, Option<f64>)> = BTreeMap::new();
        for arm in ["fresh", "persist"] {
            let first: Vec<&&BenchRow> = members
                .iter()
                .filter(|r| r.arm == arm && note_field(r, "instance=") == Some("1".to_owned()))
                .collect();
            let rest: Vec<&&BenchRow> = members
                .iter()
                .filter(|r| r.arm == arm && note_field(r, "instance=").is_some_and(|v| v != "1"))
                .collect();
            out.push_str(&format!(
                "| {} | 1 | {} | {} | {} |\n",
                arm,
                mean_opt(first.iter().map(|r| r.steps)),
                mean_opt(first.iter().map(|r| total_tokens(r))),
                passed_cell(&first),
            ));
            out.push_str(&format!(
                "| {} | 2..N | {} | {} | {} |\n",
                arm,
                mean_opt(rest.iter().map(|r| r.steps)),
                mean_opt(rest.iter().map(|r| total_tokens(r))),
                passed_cell(&rest),
            ));
            arm_means.insert(
                arm,
                (
                    mean_f64(rest.iter().map(|r| r.steps)),
                    mean_f64(rest.iter().map(|r| total_tokens(r))),
                ),
            );
        }
        let (fresh_steps, fresh_tokens) = arm_means.get("fresh").copied().unwrap_or((None, None));
        let (persist_steps, persist_tokens) =
            arm_means.get("persist").copied().unwrap_or((None, None));
        out.push_str(&format!(
            "Learning effect (instances 2..N, persist vs fresh): steps {}, tokens {}.\n\n",
            pct_vs_fresh(persist_steps, fresh_steps),
            pct_vs_fresh(persist_tokens, fresh_tokens),
        ));
    }
    out
}

fn total_tokens(row: &BenchRow) -> Option<u64> {
    // PROV-20: a missing side is unknown spend, never 0 — the
    // total exists only when both sides were reported.
    match (row.input_tokens, row.output_tokens) {
        (Some(i), Some(o)) => Some(i.saturating_add(o)),
        _ => None,
    }
}

fn mean_f64(values: impl Iterator<Item = Option<u64>>) -> Option<f64> {
    let present: Vec<u64> = values.flatten().collect();
    if present.is_empty() {
        None
    } else {
        Some(present.iter().sum::<u64>() as f64 / present.len() as f64)
    }
}

fn mean_opt(values: impl Iterator<Item = Option<u64>>) -> String {
    match mean_f64(values) {
        Some(m) => format!("{m:.1}"),
        None => "—".to_owned(),
    }
}

fn passed_cell(rows: &[&&BenchRow]) -> String {
    format!(
        "{}/{}",
        rows.iter().filter(|r| r.passed).count(),
        rows.len()
    )
}

fn pct_vs_fresh(persist: Option<f64>, fresh: Option<f64>) -> String {
    match (persist, fresh) {
        (Some(p), Some(f)) if f > 0.0 => format!("{:.1}%", (p - f) / f * 100.0),
        _ => "—".to_owned(),
    }
}

/// Read one `key=value` fragment out of a row note (`family=…`,
/// `instance=…`): the value runs to the next `;` or whitespace.
#[must_use]
pub fn note_field(row: &BenchRow, key: &str) -> Option<String> {
    let note = row.note.as_deref()?;
    let start = note.find(key)? + key.len();
    let rest = &note[start..];
    let end = rest
        .find(|c: char| c == ';' || c.is_whitespace())
        .unwrap_or(rest.len());
    let value = rest[..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(input: Option<u64>, output: Option<u64>) -> BenchRow {
        BenchRow {
            schema_version: 1,
            run_id: "r".into(),
            bank_name: "b".into(),
            bank_version: 1,
            task_id: "t".into(),
            kind: "artifact".into(),
            harness: "h".into(),
            arm: "persist".into(),
            model: "m".into(),
            provider_slug: "s".into(),
            seed: 0,
            passed: true,
            score: 1.0,
            steps: Some(1),
            input_tokens: input,
            output_tokens: output,
            wall_ms: 1,
            cost_usd: None,
            started_at_unix: 0,
            git_sha: "g".into(),
            host_cpu: "c".into(),
            note: Some("family=f1; instance=1".into()),
        }
    }

    #[test]
    fn scoped_lesson_in_real_store_counts_one() {
        // T32 item 1 regression: the writer opens `<dir>/memory.db`
        // which lands on disk as `memory.db.cdb`; the old counter
        // stat'ed `memory.db` (never exists) and counted only the
        // global scope, so a scoped lesson read back as 0.
        let dir = std::env::temp_dir().join(format!(
            "pc-t32-counter-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        {
            let store =
                primecortex_memory::MemoryStore::open(dir.join("memory.db")).expect("open store");
            let mut lesson = primecortex_memory::Lesson::new(
                "When running schema migrations, run `sqlx migrate run` for this project setup",
                // Fresh timestamp: open-time TTL prune (90d unused)
                // would otherwise delete the row before counting.
                primecortex_memory::LessonProvenance::verified(
                    "t32",
                    "s1",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(1_700_000_000, |d| d.as_secs() as i64),
                ),
            );
            lesson.scope_glob = "migrations/**".to_owned();
            store.upsert_lesson(&lesson).expect("write lesson");
        }
        assert!(
            dir.join("memory.db.cdb").exists(),
            "cdb dir must exist after writer open: {:?}",
            std::fs::read_dir(&dir)
                .map(|rd| rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
        );
        assert_eq!(store_counts(&dir).lessons, 1, "scoped lesson must count");
        // Reflections and playbook count through the same .cdb rule.
        {
            let sessions = primecortex_core::SessionStore::open(dir.join("sessions.db"))
                .expect("open sessions");
            sessions
                .add_reflection(&primecortex_core::reflect::Reflection {
                    session_id: "s1".into(),
                    trigger: primecortex_core::reflect::ReflectionTrigger::TurnOutcome {
                        outcome: "failure",
                    },
                    text: "first attempt failed on the flag".into(),
                    evidence_ids: Vec::new(),
                    created_at: 1_700_000_100,
                })
                .expect("add reflection");
        }
        {
            let store = primecortex_memory::MemoryStore::open(dir.join("memory.db"))
                .expect("reopen memory");
            primecortex_memory::save_playbook_entry(
                &store,
                &primecortex_memory::PlaybookEntry {
                    id: String::new(),
                    heading: "migrations".into(),
                    bullet: "run the migrate command before tests".into(),
                    helpful: 0,
                    harmful: 0,
                    updated_at: 1_700_000_200,
                },
            )
            .expect("save playbook");
        }
        let counts = store_counts(&dir);
        assert_eq!(counts.lessons, 1, "{counts:?}");
        assert_eq!(counts.reflections, 1, "{counts:?}");
        assert!(
            counts.playbook >= 1,
            "playbook entry must count: {counts:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn partial_token_side_has_no_total_and_is_disclosed() {
        // PROV-20 regression.
        assert_eq!(total_tokens(&row(Some(10), Some(5))), Some(15));
        assert_eq!(total_tokens(&row(Some(10), None)), None);
        assert_eq!(total_tokens(&row(None, Some(5))), None);
        let summary = render_learning_summary(&[row(Some(10), None)]);
        assert!(summary.contains("Token coverage: 1 row(s)"), "{summary}");
        assert!(summary.contains("excluded"), "{summary}");
    }
}
