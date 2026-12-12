//! Phase-0 trace analysis for the paired pilot (Opus round 4, Q1).
//!
//! Free, offline measurements over artifacts the pilot already
//! produced — no live calls, no new judging. Four questions:
//!
//! - **Discovery (A/E):** how many `fs.read` dispatches happen
//!   before the first mutating call (`fs.write` / `fs.edit`, the
//!   same write-tool definition as [`crate::taxonomy`]), per arm.
//!   Whether the *checker file itself* was among those reads is
//!   **not derivable** from the trace schema:
//!   [`ToolTraceFact`](crate::trace::ToolTraceFact) carries only
//!   the tool name (plus latency/error/byte counts) — no
//!   arguments, no target path. The report therefore carries
//!   `checker_read_rate: None` with
//!   [`CHECKER_READ_UNAVAILABLE_REASON`] instead of inventing a
//!   rate from tool-name granularity.
//! - **Failure causes (F):** every failed [`PilotRecord`] is
//!   classified from its `note` by the documented heuristic in
//!   [`classify_failure_note`]. The task-bank convention failure
//!   keeps its pre-registered marker: a note containing
//!   `not counted` (the mild counted-language reason, e.g.
//!   "goal present but not counted (checker counted 0 new
//!   items)") is a convention failure. Everything else falls
//!   through timeout / harness / build tokens to `other`.
//! - **Lesson uniqueness (B):** distinct *included* lesson ids
//!   (`kind = lesson`, `included = true`) per task / arm /
//!   globally, from `turn_injections` rows the caller read out
//!   of the session store(s) ([`read_lesson_injections`]).
//!   [`PilotRecord`] carries only eligible/included *counts* —
//!   never ids — so without injection rows the distinct counts
//!   are honest `None` with
//!   [`UNIQUE_LESSONS_UNAVAILABLE_REASON`]; the record-count
//!   sums are still reported as the fallback aggregate.
//! - **Discordance:** the frozen-vs-off discordant pairs per
//!   `(task, seed)` (both arms present, `passed` differs),
//!   against the off-vs-off noise floor Opus measured at ~12%
//!   of pairs.
//!
//! # Matching traces / injections to records
//!
//! Neither [`TurnTraceRecord`] nor `TurnInjection` knows the
//! pilot `(task, arm, seed)` cell, and [`PilotRecord`] carries
//! no session id. The bridge is the pilot runner's session-id
//! convention from `suite.rs` (`run_pilot_one`):
//! `pilot-{sanitized_task}-{arm}-seed{seed}` — see
//! [`pilot_session_id`]. Traces or injection rows whose session
//! id matches no record are counted in the report notes, never
//! silently dropped or guessed into a cell.
//!
//! # Honesty rules
//!
//! Absent evidence stays `None` (serialized `null`), never 0:
//! no failures → no convention share; no session with a first
//! edit → no reads-before-first-edit mean; no injection rows
//! supplied → no distinct-lesson counts. Empty input yields an
//! honest null report, not a fabricated zero-effect one.

use crate::suite::{PilotArm, PilotRecord};
use crate::trace::TurnTraceRecord;
use primecortex_core::{SessionStore, TurnInjection};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Why the checker-read rate cannot be computed: the trace
/// schema stores tool names only, never tool arguments or
/// target paths, so a read of the checker test file is
/// indistinguishable from any other read.
pub const CHECKER_READ_UNAVAILABLE_REASON: &str = "checker-read rate not derivable: ToolTraceFact records only the tool name (no arguments/target path), so a read of the checker test file cannot be distinguished from any other fs.read";

/// Why distinct-lesson counts are unavailable when no
/// `turn_injections` rows are supplied: pilot records carry
/// eligible/included counts, never lesson ids, and distinct
/// ids cannot be recovered from counts.
pub const UNIQUE_LESSONS_UNAVAILABLE_REASON: &str = "distinct lesson ids not derivable: no turn_injections rows supplied (PilotRecord carries eligible/included counts only, never lesson ids)";

/// One failure cause class for the Phase-0 failure census.
/// (`Phase0` prefix: [`crate::taxonomy::FailureClass`] already
/// names the trace-taxonomy classes; these classes are the
/// Opus-Q1 causes instead.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase0FailureClass {
    /// Checker did not count the artifact (hidden-convention
    /// violation): the note contains `not counted`.
    Convention,
    /// Compilation / build failure tokens (`compile`, `cargo`,
    /// `linker`, `error[E…`, `build error`).
    Build,
    /// Timeout / step-budget exhaustion tokens (`timeout`,
    /// `timed out`, `deadline`, `steps exhausted`, `step cap`,
    /// `step budget`, `loop_guard`).
    Timeout,
    /// Harness / infra failure tokens (`infra`, `harness`,
    /// `unknown_scorer`, `turn error`, `lock poisoned`).
    Harness,
    /// Anything else, including a failed record with no note.
    Other,
}

impl Phase0FailureClass {
    /// All classes, in declaration order.
    pub const ALL: [Self; 5] = [
        Self::Convention,
        Self::Build,
        Self::Timeout,
        Self::Harness,
        Self::Other,
    ];

    /// Stable snake_case name (also the serde representation).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Convention => "convention",
            Self::Build => "build",
            Self::Timeout => "timeout",
            Self::Harness => "harness",
            Self::Other => "other",
        }
    }
}

/// Classify one failed record's `note` (the record's single
/// disclosure string; taskbank verdicts arrive as
/// `taskbank: {reason}`).
///
/// Precedence, first match wins (documented heuristic):
/// 1. `not counted` substring → [`Phase0FailureClass::Convention`]
///    (the task-bank mild counted-language marker);
/// 2. timeout/step-budget tokens → `Timeout`;
/// 3. harness/infra tokens → `Harness`;
/// 4. build/compile tokens → `Build`;
/// 5. otherwise (including `None`) → `Other`.
///
/// Matching is case-insensitive substring matching on the
/// lowercased note. The order prices the most specific cause
/// first: an `infra:`-prefixed provider timeout is a timeout,
/// while harness wrapper tokens (`turn error`, `infra`,
/// `unknown_scorer`) win over build tokens inside them —
/// the wrapper, not the wrapped text, is the failure cause
/// the caller can act on.
#[must_use]
pub fn classify_failure_note(note: Option<&str>) -> Phase0FailureClass {
    let Some(note) = note else {
        return Phase0FailureClass::Other;
    };
    let lowered = note.to_ascii_lowercase();
    if lowered.contains("not counted") {
        return Phase0FailureClass::Convention;
    }
    const TIMEOUT_TOKENS: [&str; 7] = [
        "timeout",
        "timed out",
        "deadline",
        "steps exhausted",
        "step cap",
        "step budget",
        "loop_guard",
    ];
    if TIMEOUT_TOKENS.iter().any(|t| lowered.contains(t)) {
        return Phase0FailureClass::Timeout;
    }
    const HARNESS_TOKENS: [&str; 5] = [
        "infra",
        "harness",
        "unknown_scorer",
        "turn error",
        "lock poisoned",
    ];
    if HARNESS_TOKENS.iter().any(|t| lowered.contains(t)) {
        return Phase0FailureClass::Harness;
    }
    const BUILD_TOKENS: [&str; 5] = ["compile", "build error", "cargo", "linker", "error[e"];
    if BUILD_TOKENS.iter().any(|t| lowered.contains(t)) {
        return Phase0FailureClass::Build;
    }
    Phase0FailureClass::Other
}

/// Failure-class census for one scope (global, per arm).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureCounts {
    /// Convention failures (`not counted` notes).
    pub convention: usize,
    /// Build/compile failures.
    pub build: usize,
    /// Timeout / step-budget failures.
    pub timeout: usize,
    /// Harness/infra failures.
    pub harness: usize,
    /// Failures matching no token above (incl. missing notes).
    pub other: usize,
    /// All failures in scope.
    pub total: usize,
}

impl FailureCounts {
    fn add(&mut self, class: Phase0FailureClass) {
        match class {
            Phase0FailureClass::Convention => self.convention += 1,
            Phase0FailureClass::Build => self.build += 1,
            Phase0FailureClass::Timeout => self.timeout += 1,
            Phase0FailureClass::Harness => self.harness += 1,
            Phase0FailureClass::Other => self.other += 1,
        }
        self.total += 1;
    }

    /// Convention share of failures, or `None` when the scope
    /// has no failures (a share of zero failures is undefined,
    /// never reported as 0.0 or 1.0).
    #[must_use]
    pub fn convention_share(&self) -> Option<f64> {
        (self.total > 0).then(|| self.convention as f64 / self.total as f64)
    }

    /// Count of one class by name.
    #[must_use]
    pub fn get(&self, class: Phase0FailureClass) -> usize {
        match class {
            Phase0FailureClass::Convention => self.convention,
            Phase0FailureClass::Build => self.build,
            Phase0FailureClass::Timeout => self.timeout,
            Phase0FailureClass::Harness => self.harness,
            Phase0FailureClass::Other => self.other,
        }
    }
}

/// Failures of one task (concentration view): tasks with zero
/// failures are omitted from the report list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureByTask {
    /// Task id.
    pub task: String,
    /// Failed records of this task (all arms).
    pub failures: usize,
    /// … of which classified convention.
    pub convention: usize,
}

/// Reads-before-first-edit aggregate for one arm.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReadsByArm {
    /// Arm wire label (`off` / `placebo` / `frozen`).
    pub arm: String,
    /// Pilot records of this arm in the input.
    pub records: usize,
    /// Records whose session has ≥1 trace record.
    pub sessions_with_traces: usize,
    /// Traced sessions with a first mutating call (the metric
    /// is defined only there).
    pub sessions_with_first_edit: usize,
    /// Traced sessions without any mutating call (metric
    /// undefined — counted separately, never folded in as 0).
    pub sessions_without_first_edit: usize,
    /// Sum of `fs.read` counts before the first edit, over
    /// the sessions with a first edit.
    pub total_reads_before_first_edit: usize,
    /// Mean reads before first edit; `None` when no session
    /// of this arm has both traces and a first edit.
    pub mean_reads_before_first_edit: Option<f64>,
    /// Sessions with ≥1 read before their first edit.
    pub sessions_with_any_read_before_first_edit: usize,
    /// `sessions_with_any_read… / sessions_with_first_edit`;
    /// `None` when the denominator is 0.
    pub share_with_any_read_before_first_edit: Option<f64>,
    /// Of the sessions with a first edit, how many had ≥1
    /// included lesson per their record (the frozen-arm
    /// subset Opus compares against `off`).
    pub sessions_with_included_lessons: usize,
    /// Mean reads before first edit over that subset; `None`
    /// when the subset is empty.
    pub mean_reads_before_first_edit_with_included: Option<f64>,
}

/// Distinct-lesson census. The `Option` values are `Some`
/// only when the caller supplied readable `turn_injections`
/// rows; otherwise every distinct count is `None` and
/// [`reason`](Self::reason) says why. The record-count sums
/// are always filled (they are counts of inclusions, not
/// distinct ids).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UniqueLessonReport {
    /// Distinct included lesson ids across all matched
    /// sessions; `None` without injection rows.
    pub global_distinct_included: Option<usize>,
    /// Distinct included lesson ids per task (every task in
    /// the records); each `None` without injection rows.
    pub distinct_included_by_task: BTreeMap<String, Option<usize>>,
    /// Distinct included lesson ids per arm (every arm in
    /// the records); each `None` without injection rows.
    pub distinct_included_by_arm: BTreeMap<String, Option<usize>>,
    /// Sum of `PilotRecord::eligible_lessons` per arm
    /// (inclusion *events* considered, not distinct ids).
    pub record_eligible_sum_by_arm: BTreeMap<String, usize>,
    /// Sum of `PilotRecord::included_lessons` per arm
    /// (inclusion events, not distinct ids).
    pub record_included_sum_by_arm: BTreeMap<String, usize>,
    /// Why the distinct counts are unavailable; `None` when
    /// they were computed.
    pub reason: Option<String>,
}

/// One frozen-vs-off pair whose two arms disagreed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordantPair {
    /// Task id of the pair.
    pub task: String,
    /// Seed label of the pair.
    pub seed: u64,
    /// Whether the frozen arm passed.
    pub frozen_passed: bool,
    /// Whether the off arm passed.
    pub off_passed: bool,
}

impl DiscordantPair {
    /// `true` when frozen passed and off failed (a win for
    /// the treatment arm in this pair).
    #[must_use]
    pub fn frozen_only(&self) -> bool {
        self.frozen_passed && !self.off_passed
    }
}

/// The whole Phase-0 report. JSON-serializable as-is
/// (arm labels are strings; unavailable metrics are `null`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Phase0Report {
    /// Pilot records analysed.
    pub records_total: usize,
    /// Failed records analysed.
    pub failures_total: usize,
    /// Global failure-class census.
    pub failures: FailureCounts,
    /// Failure census per arm label (arms present in input).
    pub failures_by_arm: BTreeMap<String, FailureCounts>,
    /// Failure concentration per task (tasks with ≥1
    /// failure, task-id order).
    pub failures_by_task: Vec<FailureByTask>,
    /// Convention share of all failures; `None` when there
    /// are no failures.
    pub convention_share: Option<f64>,
    /// Reads-before-first-edit per arm present in the input
    /// (canonical arm order off/placebo/frozen).
    pub reads_by_arm: Vec<ReadsByArm>,
    /// Share of sessions that read the checker file before
    /// the first edit. Always `None` on today's trace schema
    /// (see [`CHECKER_READ_UNAVAILABLE_REASON`]).
    pub checker_read_rate: Option<f64>,
    /// Why `checker_read_rate` is unavailable.
    pub checker_read_reason: String,
    /// Distinct-lesson census (see [`UniqueLessonReport`]).
    pub unique_lessons: UniqueLessonReport,
    /// Frozen-vs-off discordant pairs, `(task, seed)` order.
    pub discordant_pairs: Vec<DiscordantPair>,
    /// Discordant pairs only frozen passed.
    pub discordant_frozen_only: usize,
    /// Discordant pairs only off passed.
    pub discordant_off_only: usize,
    /// Disclosure notes: duplicate cells, unmatched trace /
    /// injection sessions, missing-notes failures, absent
    /// traces. Unmatched inputs are landed here, never
    /// silently dropped.
    pub notes: Vec<String>,
}

impl Phase0Report {
    /// Pretty JSON rendering of the report.
    ///
    /// # Panics
    /// Never in practice (struct of scalars/strings/maps); a
    /// panic here would mean serde itself failed on plain data.
    #[must_use]
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("phase0 report is plain serializable data")
    }

    /// Markdown summary (the text appended to
    /// `docs/PROOF-DESIGN.md` as the Phase-0 finding section).
    /// Unavailable metrics render as `not derivable` plus
    /// their reason — the markdown never upgrades a `None`.
    #[must_use]
    pub fn to_markdown(&self) -> String {
        fn opt_f64(value: Option<f64>) -> String {
            match value {
                Some(v) => format!("{v:.3}"),
                None => "not derivable".to_owned(),
            }
        }
        let mut out = String::new();
        out.push_str("## Phase-0 trace analysis (Opus R4 Q1)\n\n");
        out.push_str(&format!(
            "Records analysed: {} (failures: {}).\n\n",
            self.records_total, self.failures_total
        ));
        out.push_str("### Failure classes (from record notes)\n\n");
        out.push_str("| class | count |\n|---|---|\n");
        for class in Phase0FailureClass::ALL {
            out.push_str(&format!(
                "| {} | {} |\n",
                class.as_str(),
                self.failures.get(class)
            ));
        }
        match self.convention_share {
            Some(share) => out.push_str(&format!(
                "\nConvention share of failures: {:.3} ({}/{}).\n",
                share, self.failures.convention, self.failures.total
            )),
            None => {
                out.push_str("\nConvention share: not derivable (no failures in input).\n");
            }
        }
        if !self.failures_by_task.is_empty() {
            out.push_str(
                "\nFailures by task:\n\n| task | failures | convention |\n|---|---|---|\n",
            );
            for row in &self.failures_by_task {
                out.push_str(&format!(
                    "| {} | {} | {} |\n",
                    row.task, row.failures, row.convention
                ));
            }
        }
        out.push_str("\n### Reads before first edit (fs.read before first fs.write/fs.edit)\n\n");
        if self
            .reads_by_arm
            .iter()
            .all(|a| a.mean_reads_before_first_edit.is_none())
        {
            out.push_str(
                "Not derivable per arm (no matched session with both traces and a first edit; \
                 see notes below).\n",
            );
        } else {
            out.push_str(
                "| arm | sessions | with traces | with first edit | mean reads | \
                 share with any read | mean reads (with included lessons) |\n\
                 |---|---|---|---|---|---|---|\n",
            );
            for arm in &self.reads_by_arm {
                out.push_str(&format!(
                    "| {} | {} | {} | {} | {} | {} | {} |\n",
                    arm.arm,
                    arm.records,
                    arm.sessions_with_traces,
                    arm.sessions_with_first_edit,
                    opt_f64(arm.mean_reads_before_first_edit),
                    opt_f64(arm.share_with_any_read_before_first_edit),
                    opt_f64(arm.mean_reads_before_first_edit_with_included),
                ));
            }
        }
        match self.checker_read_rate {
            Some(rate) => {
                out.push_str(&format!("\nChecker-read rate: {rate:.3}.\n"));
            }
            None => {
                let reason = self
                    .checker_read_reason
                    .strip_prefix("checker-read rate not derivable: ")
                    .unwrap_or(&self.checker_read_reason);
                out.push_str(&format!("\nChecker-read rate: not derivable ({reason}).\n"));
            }
        }
        out.push_str("\n### Unique lessons\n\n");
        match self.unique_lessons.global_distinct_included {
            Some(distinct) => {
                out.push_str(&format!(
                    "Distinct included lesson ids (global): {distinct} \
                     (inclusion events per arm in the JSON report).\n"
                ));
            }
            None => {
                let reason = self
                    .unique_lessons
                    .reason
                    .as_deref()
                    .unwrap_or("distinct lesson ids not derivable");
                out.push_str(&format!(
                    "Distinct included lesson ids: not derivable ({reason}).\n"
                ));
            }
        }
        out.push_str("\n### Discordant pairs (frozen vs off)\n\n");
        out.push_str(&format!(
            "{} discordant pair(s): {} frozen-only, {} off-only.\n",
            self.discordant_pairs.len(),
            self.discordant_frozen_only,
            self.discordant_off_only
        ));
        if !self.discordant_pairs.is_empty() {
            out.push_str("\n| task | seed | frozen passed | off passed |\n|---|---|---|---|\n");
            for pair in &self.discordant_pairs {
                out.push_str(&format!(
                    "| {} | {} | {} | {} |\n",
                    pair.task, pair.seed, pair.frozen_passed, pair.off_passed
                ));
            }
        }
        if !self.notes.is_empty() {
            out.push_str("\nNotes:\n\n");
            for note in &self.notes {
                out.push_str(&format!("- {note}\n"));
            }
        }
        out
    }
}

/// Sanitized session-id tag, mirroring `sanitize_tag` in
/// `suite.rs`: ASCII alphanumerics and `-` survive, every
/// other character becomes `_`.
fn sanitize_tag(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Session id the pilot runner assigns to one
/// `(task, arm, seed)` run (`run_pilot_one` in `suite.rs`):
/// `pilot-{sanitized_task}-{arm}-seed{seed}`. This is the
/// bridge that lets trace/injection session ids be matched
/// back to records; if the runner's convention ever changes,
/// matches here stop (honestly, via the unmatched notes)
/// rather than guessing.
#[must_use]
pub fn pilot_session_id(task: &str, arm: PilotArm, seed: u64) -> String {
    format!("pilot-{}-{}-seed{seed}", sanitize_tag(task), arm.as_str())
}

/// `fs.read` dispatches before the first mutating call in one
/// session's traces, ordered by `(turn_index, step)` then
/// in-step tool order. Mutating = `fs.write` / `fs.edit`
/// (the taxonomy write-tool definition; `shell.run` carries
/// no arguments in the trace, so whether it edited anything
/// is unknowable here and it does not stop the count).
///
/// Returns `None` when the session never mutates — "reads
/// before the first edit" is undefined without a first edit,
/// never reported as if every read preceded one.
#[must_use]
pub fn reads_before_first_edit(traces: &[TurnTraceRecord]) -> Option<usize> {
    reads_before_first_edit_iter(traces.iter())
}

fn reads_before_first_edit_iter<'a>(
    traces: impl Iterator<Item = &'a TurnTraceRecord>,
) -> Option<usize> {
    let mut ordered: Vec<&TurnTraceRecord> = traces.collect();
    ordered.sort_by_key(|r| (r.turn_index, r.step));
    let mut reads = 0usize;
    for record in ordered {
        for tool in &record.tools {
            if is_mutating_tool(&tool.name) {
                return Some(reads);
            }
            if tool.name == "fs.read" {
                reads += 1;
            }
        }
    }
    None
}

fn is_mutating_tool(name: &str) -> bool {
    matches!(name, "fs.write" | "fs.edit")
}

/// Read `turn_injections` rows for `session_ids` out of a
/// session store. Returns `(rows, notes)`: rows from sessions
/// that read cleanly (all kinds; the analysis filters
/// `kind = lesson`), and one note per session whose read
/// failed — a failed read degrades to a note here, and the
/// caller decides whether the partial row set may be passed
/// as `Some` to [`analyze_phase0`].
#[must_use]
pub fn read_lesson_injections(
    store: &SessionStore,
    session_ids: &[String],
) -> (Vec<TurnInjection>, Vec<String>) {
    let mut rows = Vec::new();
    let mut notes = Vec::new();
    for session_id in session_ids {
        match store.turn_injections(session_id) {
            Ok(mut session_rows) => rows.append(&mut session_rows),
            Err(e) => notes.push(format!("turn_injections({session_id}): {e}")),
        }
    }
    (rows, notes)
}

/// Run the Phase-0 analysis over pilot records, turn traces
/// and (optionally) session-store injection rows.
///
/// - `records`: the pilot output rows.
/// - `traces`: `TurnTraceRecord`s whose `session_id` follows
///   the pilot convention ([`pilot_session_id`]); unmatched
///   sessions are noted, not dropped silently.
/// - `lesson_injections`: `turn_injections` rows read from
///   the session store(s) via [`read_lesson_injections`].
///   `Some` asserts the rows are the complete readable log
///   for the sessions they cover; `None` (store gone /
///   unreadable) makes every distinct-lesson count `None`
///   with [`UNIQUE_LESSONS_UNAVAILABLE_REASON`].
///
/// Duplicate `(task, arm, seed)` records: the last record
/// wins for session matching and pairing (the same rule the
/// suite's paired-delta builder uses); the duplicate count is
/// noted.
#[must_use]
pub fn analyze_phase0(
    records: &[PilotRecord],
    traces: &[TurnTraceRecord],
    lesson_injections: Option<&[TurnInjection]>,
) -> Phase0Report {
    let mut notes: Vec<String> = Vec::new();

    // --- failure census -------------------------------------
    let mut failures = FailureCounts::default();
    let mut failures_by_arm: BTreeMap<String, FailureCounts> = BTreeMap::new();
    let mut by_task: BTreeMap<String, FailureByTask> = BTreeMap::new();
    let mut failures_without_note = 0usize;
    for record in records {
        let arm_counts = failures_by_arm
            .entry(record.arm.as_str().to_owned())
            .or_default();
        if record.passed {
            continue;
        }
        if record.note.is_none() {
            failures_without_note += 1;
        }
        let class = classify_failure_note(record.note.as_deref());
        failures.add(class);
        arm_counts.add(class);
        let row = by_task
            .entry(record.task.clone())
            .or_insert_with(|| FailureByTask {
                task: record.task.clone(),
                failures: 0,
                convention: 0,
            });
        row.failures += 1;
        if class == Phase0FailureClass::Convention {
            row.convention += 1;
        }
    }
    if failures_without_note > 0 {
        notes.push(format!(
            "{failures_without_note} failed record(s) without a note classified as other"
        ));
    }
    let convention_share = failures.convention_share();

    // --- session matching -----------------------------------
    // session_id -> record index (last duplicate wins).
    let mut session_to_record: BTreeMap<String, usize> = BTreeMap::new();
    let mut duplicate_cells = 0usize;
    for (idx, record) in records.iter().enumerate() {
        let session_id = pilot_session_id(&record.task, record.arm, record.seed);
        if session_to_record.insert(session_id, idx).is_some() {
            duplicate_cells += 1;
        }
    }
    if duplicate_cells > 0 {
        notes.push(format!(
            "{duplicate_cells} duplicate (task, arm, seed) cell(s): last record wins for matching"
        ));
    }

    let mut traces_by_session: BTreeMap<&str, Vec<&TurnTraceRecord>> = BTreeMap::new();
    for trace in traces {
        traces_by_session
            .entry(trace.session_id.as_str())
            .or_default()
            .push(trace);
    }
    let unmatched_trace_sessions = traces_by_session
        .keys()
        .filter(|sid| !session_to_record.contains_key(**sid))
        .count();
    if unmatched_trace_sessions > 0 {
        notes.push(format!(
            "{unmatched_trace_sessions} trace session(s) matched no pilot record (ignored for per-arm reads)"
        ));
    }
    if traces.is_empty() && !records.is_empty() {
        notes.push(
            "no TurnTraceRecords supplied: reads-before-first-edit unavailable for every arm"
                .to_owned(),
        );
    }

    // --- reads before first edit, per arm -------------------
    let mut reads_by_arm: Vec<ReadsByArm> = Vec::new();
    for arm in PilotArm::all() {
        let arm_records: Vec<&PilotRecord> = records.iter().filter(|r| r.arm == arm).collect();
        if arm_records.is_empty() {
            continue;
        }
        let mut stats = ReadsByArm {
            arm: arm.as_str().to_owned(),
            records: arm_records.len(),
            sessions_with_traces: 0,
            sessions_with_first_edit: 0,
            sessions_without_first_edit: 0,
            total_reads_before_first_edit: 0,
            mean_reads_before_first_edit: None,
            sessions_with_any_read_before_first_edit: 0,
            share_with_any_read_before_first_edit: None,
            sessions_with_included_lessons: 0,
            mean_reads_before_first_edit_with_included: None,
        };
        let mut included_total_reads = 0usize;
        for record in &arm_records {
            let session_id = pilot_session_id(&record.task, record.arm, record.seed);
            let Some(session_traces) = traces_by_session.get(session_id.as_str()) else {
                continue;
            };
            stats.sessions_with_traces += 1;
            match reads_before_first_edit_iter(session_traces.iter().copied()) {
                Some(reads) => {
                    stats.sessions_with_first_edit += 1;
                    stats.total_reads_before_first_edit += reads;
                    if reads > 0 {
                        stats.sessions_with_any_read_before_first_edit += 1;
                    }
                    if record.included_lessons > 0 {
                        stats.sessions_with_included_lessons += 1;
                        included_total_reads += reads;
                    }
                }
                None => stats.sessions_without_first_edit += 1,
            }
        }
        if stats.sessions_with_first_edit > 0 {
            let n = stats.sessions_with_first_edit as f64;
            stats.mean_reads_before_first_edit =
                Some(stats.total_reads_before_first_edit as f64 / n);
            stats.share_with_any_read_before_first_edit =
                Some(stats.sessions_with_any_read_before_first_edit as f64 / n);
        }
        if stats.sessions_with_included_lessons > 0 {
            stats.mean_reads_before_first_edit_with_included =
                Some(included_total_reads as f64 / stats.sessions_with_included_lessons as f64);
        }
        reads_by_arm.push(stats);
    }

    // --- unique lessons -------------------------------------
    let mut record_eligible_sum_by_arm: BTreeMap<String, usize> = BTreeMap::new();
    let mut record_included_sum_by_arm: BTreeMap<String, usize> = BTreeMap::new();
    for record in records {
        *record_eligible_sum_by_arm
            .entry(record.arm.as_str().to_owned())
            .or_default() += record.eligible_lessons;
        *record_included_sum_by_arm
            .entry(record.arm.as_str().to_owned())
            .or_default() += record.included_lessons;
    }
    let unique_lessons = match lesson_injections {
        Some(rows) => {
            let mut global: BTreeSet<&str> = BTreeSet::new();
            let mut per_task: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
            let mut per_arm: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
            let mut unmatched_rows = 0usize;
            for row in rows.iter().filter(|r| r.kind == "lesson" && r.included) {
                let Some(&record_idx) = session_to_record.get(row.session_id.as_str()) else {
                    unmatched_rows += 1;
                    continue;
                };
                let record = &records[record_idx];
                global.insert(row.item_id.as_str());
                per_task
                    .entry(record.task.clone())
                    .or_default()
                    .insert(row.item_id.as_str());
                per_arm
                    .entry(record.arm.as_str().to_owned())
                    .or_default()
                    .insert(row.item_id.as_str());
            }
            if unmatched_rows > 0 {
                notes.push(format!(
                    "{unmatched_rows} included lesson injection row(s) matched no pilot record (ignored for distinct counts)"
                ));
            }
            // Every task / arm present in the records gets an
            // entry (0 distinct when no included row matched
            // it) — the map shape mirrors the None branch.
            let mut distinct_by_task: BTreeMap<String, Option<usize>> = BTreeMap::new();
            for task in records
                .iter()
                .map(|r| r.task.as_str())
                .collect::<BTreeSet<_>>()
            {
                distinct_by_task.insert(
                    task.to_owned(),
                    Some(per_task.get(task).map_or(0, BTreeSet::len)),
                );
            }
            let mut distinct_by_arm: BTreeMap<String, Option<usize>> = BTreeMap::new();
            for arm in PilotArm::all() {
                let label = arm.as_str();
                if records.iter().any(|r| r.arm == arm) {
                    distinct_by_arm.insert(
                        label.to_owned(),
                        Some(per_arm.get(label).map_or(0, BTreeSet::len)),
                    );
                }
            }
            UniqueLessonReport {
                global_distinct_included: Some(global.len()),
                distinct_included_by_task: distinct_by_task,
                distinct_included_by_arm: distinct_by_arm,
                record_eligible_sum_by_arm,
                record_included_sum_by_arm,
                reason: None,
            }
        }
        None => {
            let mut distinct_by_task: BTreeMap<String, Option<usize>> = BTreeMap::new();
            for task in records
                .iter()
                .map(|r| r.task.as_str())
                .collect::<BTreeSet<_>>()
            {
                distinct_by_task.insert(task.to_owned(), None);
            }
            let mut distinct_by_arm: BTreeMap<String, Option<usize>> = BTreeMap::new();
            for arm in PilotArm::all() {
                if records.iter().any(|r| r.arm == arm) {
                    distinct_by_arm.insert(arm.as_str().to_owned(), None);
                }
            }
            UniqueLessonReport {
                global_distinct_included: None,
                distinct_included_by_task: distinct_by_task,
                distinct_included_by_arm: distinct_by_arm,
                record_eligible_sum_by_arm,
                record_included_sum_by_arm,
                reason: Some(UNIQUE_LESSONS_UNAVAILABLE_REASON.to_owned()),
            }
        }
    };

    // --- discordant pairs frozen vs off ---------------------
    let passed_by_cell = |arm: PilotArm| -> BTreeMap<(String, u64), bool> {
        let mut map: BTreeMap<(String, u64), bool> = BTreeMap::new();
        for record in records.iter().filter(|r| r.arm == arm) {
            map.insert((record.task.clone(), record.seed), record.passed);
        }
        map
    };
    let frozen = passed_by_cell(PilotArm::Frozen);
    let off = passed_by_cell(PilotArm::Off);
    let mut discordant_pairs: Vec<DiscordantPair> = Vec::new();
    for ((task, seed), frozen_passed) in &frozen {
        if let Some(off_passed) = off.get(&(task.clone(), *seed))
            && off_passed != frozen_passed
        {
            discordant_pairs.push(DiscordantPair {
                task: task.clone(),
                seed: *seed,
                frozen_passed: *frozen_passed,
                off_passed: *off_passed,
            });
        }
    }
    let discordant_frozen_only = discordant_pairs.iter().filter(|p| p.frozen_only()).count();
    let discordant_off_only = discordant_pairs.len() - discordant_frozen_only;

    Phase0Report {
        records_total: records.len(),
        failures_total: failures.total,
        failures,
        failures_by_arm,
        failures_by_task: by_task.into_values().collect(),
        convention_share,
        reads_by_arm,
        checker_read_rate: None,
        checker_read_reason: CHECKER_READ_UNAVAILABLE_REASON.to_owned(),
        unique_lessons,
        discordant_pairs,
        discordant_frozen_only,
        discordant_off_only,
        notes,
    }
}
