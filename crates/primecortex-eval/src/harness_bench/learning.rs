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
//! `family=…; instance=…; lessons+<n>` (global-scope lesson-count
//! delta in that data dir's memory store during the instance).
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
    let mut tasks: Vec<&HarnessTask> = bank
        .tasks
        .iter()
        .filter(|t| t.family == family)
        .collect();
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

/// Global-scope lesson count in `<data_dir>/memory.db` (0 when the
/// store does not exist yet or cannot be opened). Scoped lessons
/// are counted by snapshot-hash change in the row-note delta only
/// via this global count — see module docs.
fn global_lesson_count(data_dir: &Path) -> i64 {
    let db = data_dir.join("memory.db");
    if !db.exists() {
        return 0;
    }
    match primecortex_memory::MemoryStore::open(&db) {
        Ok(store) => store.lessons_for_scope("").map_or(0, |v| v.len() as i64),
        Err(_) => 0,
    }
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
    let scratch = std::env::temp_dir().join(format!(
        "pc-harness-learning-{}-{seq}",
        std::process::id()
    ));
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
                let before = global_lesson_count(&data_dir);
                let single = HarnessBank {
                    version: bank.version,
                    name: bank.name.clone(),
                    root: bank.root.clone(),
                    tasks: vec![task.clone()],
                };
                let mut one_opts = opts.clone();
                one_opts.runs = 1;
                one_opts.data_dir = Some(data_dir.clone());
                let mut produced =
                    run_bank(&single, Arc::clone(&provider), &one_opts).await;
                let after = global_lesson_count(&data_dir);
                let delta = after - before;
                for row in &mut produced {
                    let mode = row.arm.clone();
                    row.arm = arm.as_str().to_owned();
                    let stamp = format!(
                        "family={family}; instance={}; arm_mode={mode}; lessons+{delta}",
                        task.instance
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
                .filter(|r| {
                    r.arm == arm
                        && note_field(r, "instance=")
                            .is_some_and(|v| v != "1")
                })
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
    match (row.input_tokens, row.output_tokens) {
        (Some(i), Some(o)) => Some(i + o),
        (Some(i), None) => Some(i),
        (None, Some(o)) => Some(o),
        (None, None) => None,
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
    format!("{}/{}", rows.iter().filter(|r| r.passed).count(), rows.len())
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
