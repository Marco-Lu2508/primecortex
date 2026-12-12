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
//! # Offline audit (Opus round 5, Q2 a–d)
//!
//! Four further free measurements over the Phase-2 pilot,
//! implemented at the bottom of this module as small pure
//! functions over caller-supplied passages/counts (no live
//! calls, no store reads): [`audit_inclusion`] (whose family
//! was included, as far as eligible/included counts plus the
//! caller's pool composition can prove it),
//! [`classify_token_diff`] (literal checker tokens vs oracle /
//! distilled / seed texts), [`analyze_acted_on`]
//! (transcript-based: did post-inclusion actions ever use the
//! lesson's load-bearing token), and [`diff_train_test`]
//! (train vs test checker dimensions). Absent evidence stays
//! `None` / `NotDerivable` with a reason — in particular the
//! Phase-2 distilled lesson texts and transcripts were not
//! persisted (temp stores deleted), so the distilled side of
//! the token diff and the whole acted-on test are honest
//! `None` for that pilot, never reconstructed.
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

// ---------------------------------------------------------------------------
// Offline audit (Opus round 5, Q2 a–d). Pure functions over
// caller-supplied counts/passages; absent evidence is an honest
// `None` / `NotDerivable` with a reason, never a reconstruction.
// ---------------------------------------------------------------------------

/// Why family attribution of inclusions is unavailable from
/// pilot records alone: `PilotRecord` carries eligible/included
/// distinct-id *counts* per session, never ids or families, and
/// the Phase-2 per-run session stores (the `turn_injections`
/// rows with ids) were deleted after the run.
pub const INCLUSION_FAMILY_UNAVAILABLE_REASON: &str = "family of included lessons not derivable: PilotRecord carries eligible/included counts only (never lesson ids) and the Phase-2 session stores were deleted (temp stores gone); only count bounds from the caller's pool composition are provable";

/// Why the acted-on test (Q2c) is unavailable for the Phase-2
/// pilot: no transcripts were persisted — neither the per-run
/// `SessionStore` (messages / `turn_injections`) nor tool-call
/// arguments (`ToolTraceFact` carries tool names only). The
/// next pilot must persist both (see [`analyze_acted_on`]).
pub const ACTED_ON_UNAVAILABLE_REASON: &str = "acted-on test not derivable: no transcripts persisted for the Phase-2 pilot (per-run SessionStores deleted; ToolTraceFact records tool names only, never arguments/target paths). Instrumentation needed for the next pilot: persist each run's SessionStore (injection rows + messages/tool calls with arguments) keyed by (task, arm, seed), then re-run analyze_acted_on over post-inclusion action texts";

/// Per-seed eligible/included distinct-lesson counts of one
/// frozen session (see [`audit_inclusion`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionSessionCount {
    /// Seed label of the session.
    pub seed: u64,
    /// Distinct eligible lesson ids (`PilotRecord` count).
    pub eligible: usize,
    /// Distinct included lesson ids (`PilotRecord` count).
    pub included: usize,
}

/// What the eligible/included record counts prove about which
/// family the frozen inclusions belonged to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InclusionVerdict {
    /// The pool contained only own-family lessons and at least
    /// one inclusion happened: every inclusion was own-family.
    FamilyProven,
    /// The pool contained zero own-family lessons but inclusions
    /// happened: every inclusion was necessarily foreign.
    ForeignOnlyProven,
    /// Some own-family inclusions are forced by the counts
    /// (a session included more distinct lessons than the whole
    /// foreign pool holds), but the exact attribution per
    /// session/lesson is not derivable.
    PartiallyProven,
    /// Frozen sessions exist and none included anything.
    NoInclusions,
    /// Records carry counts only and the pool premise cannot
    /// force any attribution (or no frozen records / an invalid
    /// pool premise was supplied).
    NotDerivable,
}

/// Q2a inclusion audit for one task's frozen arm, from record
/// counts plus the caller's pool composition (lesson counts per
/// family in the frozen pool, e.g. from the pilot report's
/// train notes). `PilotRecord` eligible/included are distinct
/// lesson-id counts per session (see `injection_lesson_counts`
/// in `suite.rs`), so per session at most `foreign` of the
/// included can be foreign and at most `own` can be own-family —
/// which yields the provable bounds reported here. Exact
/// per-session family attribution needs lesson ids
/// ([`INCLUSION_FAMILY_UNAVAILABLE_REASON`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InclusionAudit {
    /// Task id audited.
    pub task: String,
    /// Arm audited (always `frozen`: the inclusion question).
    pub arm: String,
    /// Frozen records of this task in the input.
    pub sessions: usize,
    /// Sessions with `eligible ≥ 1`.
    pub sessions_with_eligible: usize,
    /// Sessions with `included ≥ 1`.
    pub sessions_with_included: usize,
    /// Sum of eligible distinct-id counts over the sessions.
    pub eligible_sum: usize,
    /// Sum of included distinct-id counts over the sessions.
    pub included_sum: usize,
    /// Own-family lessons in the frozen pool (caller premise).
    pub own_family_lessons_in_pool: usize,
    /// All lessons in the frozen pool (caller premise).
    pub pool_lessons: usize,
    /// Foreign (other-family) lessons in the pool:
    /// `pool_lessons − own_family_lessons_in_pool`, saturating.
    pub foreign_lessons_in_pool: usize,
    /// Lower bound on own-family inclusion events, forced by
    /// the counts (`Σ max(0, includedᵢ − foreign)`). When the
    /// pool premise is invalid this is the trivial bound 0.
    pub min_family_included_sum: usize,
    /// Upper bound on own-family inclusion events
    /// (`Σ min(includedᵢ, own)`). When the pool premise is
    /// invalid this is the trivial bound `included_sum`.
    pub max_family_included_sum: usize,
    /// Per-seed counts, seed order.
    pub per_seed: Vec<InclusionSessionCount>,
    /// Attribution verdict (see [`InclusionVerdict`]).
    pub verdict: InclusionVerdict,
    /// Why this verdict — and what would be needed for more.
    pub reason: String,
}

/// Run the Q2a inclusion audit for `task` over `records`
/// (frozen arm only), given the frozen pool composition:
/// `own_family_lessons` lessons of this task's family out of
/// `pool_lessons` pooled lessons in total. Empty input (or no
/// frozen record for the task) yields zero counts and
/// [`InclusionVerdict::NotDerivable`], never a fabricated zero
/// attribution.
#[must_use]
pub fn audit_inclusion(
    records: &[PilotRecord],
    task: &str,
    own_family_lessons: usize,
    pool_lessons: usize,
) -> InclusionAudit {
    let foreign = pool_lessons.saturating_sub(own_family_lessons);
    let premise_valid = pool_lessons >= own_family_lessons;
    let mut per_seed: Vec<InclusionSessionCount> = records
        .iter()
        .filter(|r| r.arm == PilotArm::Frozen && r.task == task)
        .map(|r| InclusionSessionCount {
            seed: r.seed,
            eligible: r.eligible_lessons,
            included: r.included_lessons,
        })
        .collect();
    per_seed.sort_by_key(|s| s.seed);
    let sessions = per_seed.len();
    let eligible_sum: usize = per_seed.iter().map(|s| s.eligible).sum();
    let included_sum: usize = per_seed.iter().map(|s| s.included).sum();
    let sessions_with_eligible = per_seed.iter().filter(|s| s.eligible > 0).count();
    let sessions_with_included = per_seed.iter().filter(|s| s.included > 0).count();
    let (min_family, max_family) = if premise_valid {
        (
            per_seed
                .iter()
                .map(|s| s.included.saturating_sub(foreign))
                .sum(),
            per_seed
                .iter()
                .map(|s| s.included.min(own_family_lessons))
                .sum(),
        )
    } else {
        (0, included_sum)
    };
    let (verdict, reason) = if !premise_valid {
        (
            InclusionVerdict::NotDerivable,
            format!(
                "pool premise invalid: own_family_lessons ({own_family_lessons}) exceeds \
                 pool_lessons ({pool_lessons}); family attribution not derivable \
                 ({INCLUSION_FAMILY_UNAVAILABLE_REASON})"
            ),
        )
    } else if sessions == 0 {
        (
            InclusionVerdict::NotDerivable,
            format!(
                "no frozen records for task {task} in input; {INCLUSION_FAMILY_UNAVAILABLE_REASON}"
            ),
        )
    } else if included_sum == 0 {
        (
            InclusionVerdict::NoInclusions,
            format!(
                "{sessions} frozen session(s) for {task} included nothing \
                 (eligible sum {eligible_sum}); no family attribution arises"
            ),
        )
    } else if own_family_lessons == 0 {
        (
            InclusionVerdict::ForeignOnlyProven,
            format!(
                "pool holds 0 own-family lessons for {task} but {included_sum} inclusion \
                 event(s) happened over {sessions_with_included}/{sessions} session(s): \
                 every inclusion was necessarily a foreign-family lesson \
                 ({INCLUSION_FAMILY_UNAVAILABLE_REASON})"
            ),
        )
    } else if foreign == 0 {
        (
            InclusionVerdict::FamilyProven,
            format!(
                "pool holds only the {own_family_lessons} own-family lesson(s) for {task} \
                 and {included_sum} inclusion event(s) happened: every inclusion was \
                 own-family by pool composition"
            ),
        )
    } else if min_family > 0 {
        (
            InclusionVerdict::PartiallyProven,
            format!(
                "own-family inclusions forced by counts: at least {min_family} and at most \
                 {max_family} of {included_sum} inclusion event(s) for {task} were \
                 own-family (pool: {own_family_lessons} own + {foreign} foreign); exact \
                 per-session attribution {INCLUSION_FAMILY_UNAVAILABLE_REASON}"
            ),
        )
    } else {
        (
            InclusionVerdict::NotDerivable,
            format!(
                "counts cannot force any own-family inclusion for {task}: own-family \
                 inclusions lie between {min_family} and {max_family} of {included_sum} \
                 event(s) (pool: {own_family_lessons} own + {foreign} foreign); \
                 {INCLUSION_FAMILY_UNAVAILABLE_REASON}"
            ),
        )
    };
    InclusionAudit {
        task: task.to_owned(),
        arm: PilotArm::Frozen.as_str().to_owned(),
        sessions,
        sessions_with_eligible,
        sessions_with_included,
        eligible_sum,
        included_sum,
        own_family_lessons_in_pool: own_family_lessons,
        pool_lessons,
        foreign_lessons_in_pool: foreign,
        min_family_included_sum: min_family,
        max_family_included_sum: max_family,
        per_seed,
        verdict,
        reason,
    }
}

/// Opus Q2b diagnosis from which side carries the literal
/// checker tokens. `Contains` means *all* supplied tokens are
/// present in that side's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenDiffClassification {
    /// Oracle and distilled texts both carry every token.
    BothContain,
    /// Oracle carries every token, the distilled text misses
    /// some: Opus's "distillation lost the specific" (and the
    /// oracle is near-literal on those tokens).
    OracleContainsDistilledMisses,
    /// Distilled text carries every token, the oracle misses
    /// some: the learned lesson is at least as specific as the
    /// hand-written one.
    DistilledContainsOracleMisses,
    /// Neither side carries every token.
    NeitherContains,
    /// Oracle carries every token; the distilled side is
    /// unknown (texts not supplied / not persisted), so
    /// distillation-vs-leak cannot be separated on this data.
    OracleContainsDistilledUnknown,
    /// Oracle misses tokens; distilled side unknown.
    OracleMissesDistilledUnknown,
    /// No (non-empty) tokens supplied: nothing to grep for.
    NotDerivable,
}

/// Q2b load-bearing token diff result. Present/missing lists
/// preserve the caller's token strings (trimmed); matching is
/// case-insensitive substring search. The distilled and seed
/// lists are `None` exactly when that side was not supplied —
/// an absent text is never reported as "contains nothing".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenDiffReport {
    /// Literal checker tokens grepped for (trimmed, non-empty).
    pub tokens: Vec<String>,
    /// Tokens found in the oracle text.
    pub oracle_present: Vec<String>,
    /// Tokens missing from the oracle text.
    pub oracle_missing: Vec<String>,
    /// Tokens found in the distilled text(s); `None` when no
    /// distilled text was supplied.
    pub distilled_present: Option<Vec<String>>,
    /// Tokens missing from the distilled text(s); `None` when
    /// no distilled text was supplied.
    pub distilled_missing: Option<Vec<String>>,
    /// Tokens found in the seed workspace text(s); `None` when
    /// no seed text was supplied.
    pub seed_present: Option<Vec<String>>,
    /// Tokens missing from the seed workspace text(s); `None`
    /// when no seed text was supplied.
    pub seed_missing: Option<Vec<String>>,
    /// Opus Q2b classification (see [`TokenDiffClassification`]).
    pub classification: TokenDiffClassification,
    /// Why this classification — including what evidence is
    /// missing when a side is unknown.
    pub reason: String,
}

fn split_present_missing(tokens: &[String], haystack_lower: &str) -> (Vec<String>, Vec<String>) {
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for token in tokens {
        if haystack_lower.contains(&token.to_ascii_lowercase()) {
            present.push(token.clone());
        } else {
            missing.push(token.clone());
        }
    }
    (present, missing)
}

/// Q2b load-bearing token diff: grep the literal `tokens`
/// (extracted by the caller from the checker conditions, e.g.
/// a file name, a gate literal, a required entry) in the
/// oracle lesson text, the distilled lesson text(s) and the
/// seed workspace text(s). `distilled = None` means the
/// distilled texts are unavailable (e.g. Phase-2 temp stores
/// deleted) — reported as unknown, never as empty. An empty
/// `seed_texts` likewise means "no seed text supplied".
/// Empty/blank tokens yield [`TokenDiffClassification::NotDerivable`].
#[must_use]
pub fn classify_token_diff(
    tokens: &[&str],
    oracle_text: &str,
    distilled_text: Option<&str>,
    seed_texts: &[&str],
) -> TokenDiffReport {
    let tokens: Vec<String> = tokens
        .iter()
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect();
    let (oracle_present, oracle_missing) =
        split_present_missing(&tokens, &oracle_text.to_ascii_lowercase());
    let (distilled_present, distilled_missing) = match distilled_text {
        Some(text) => {
            let (present, missing) = split_present_missing(&tokens, &text.to_ascii_lowercase());
            (Some(present), Some(missing))
        }
        None => (None, None),
    };
    let (seed_present, seed_missing) = if seed_texts.is_empty() {
        (None, None)
    } else {
        let joined = seed_texts.join("\n").to_ascii_lowercase();
        let (present, missing) = split_present_missing(&tokens, &joined);
        (Some(present), Some(missing))
    };
    if tokens.is_empty() {
        return TokenDiffReport {
            tokens,
            oracle_present,
            oracle_missing,
            distilled_present,
            distilled_missing,
            seed_present,
            seed_missing,
            classification: TokenDiffClassification::NotDerivable,
            reason: "no load-bearing tokens supplied: token diff not derivable".to_owned(),
        };
    }
    let oracle_all = oracle_missing.is_empty();
    let classification = match &distilled_missing {
        Some(missing) => {
            let distilled_all = missing.is_empty();
            match (oracle_all, distilled_all) {
                (true, true) => TokenDiffClassification::BothContain,
                (true, false) => TokenDiffClassification::OracleContainsDistilledMisses,
                (false, true) => TokenDiffClassification::DistilledContainsOracleMisses,
                (false, false) => TokenDiffClassification::NeitherContains,
            }
        }
        None => {
            if oracle_all {
                TokenDiffClassification::OracleContainsDistilledUnknown
            } else {
                TokenDiffClassification::OracleMissesDistilledUnknown
            }
        }
    };
    let reason = match classification {
        TokenDiffClassification::BothContain => format!(
            "oracle and distilled both carry all {} token(s): no distillation loss on \
             these tokens",
            tokens.len()
        ),
        TokenDiffClassification::OracleContainsDistilledMisses => format!(
            "oracle carries all {} token(s) but the distilled text misses {}: \
             distillation lost the specific (oracle is near-literal on these tokens)",
            tokens.len(),
            distilled_missing.as_ref().map_or(0, Vec::len)
        ),
        TokenDiffClassification::DistilledContainsOracleMisses => format!(
            "distilled text carries all {} token(s) but the oracle misses {}",
            tokens.len(),
            oracle_missing.len()
        ),
        TokenDiffClassification::NeitherContains => format!(
            "neither oracle nor distilled carries all {} token(s) (oracle misses {}, \
             distilled misses {})",
            tokens.len(),
            oracle_missing.len(),
            distilled_missing.as_ref().map_or(0, Vec::len)
        ),
        TokenDiffClassification::OracleContainsDistilledUnknown => format!(
            "oracle carries all {} token(s) (near-literal on these tokens) but the \
             distilled texts are unavailable, so distillation loss cannot be assessed; \
             seed presence: {}",
            tokens.len(),
            seed_presence_text(&seed_present)
        ),
        TokenDiffClassification::OracleMissesDistilledUnknown => format!(
            "oracle misses {} of {} token(s) and the distilled texts are unavailable, so \
             neither side's specificity is established; seed presence: {}",
            oracle_missing.len(),
            tokens.len(),
            seed_presence_text(&seed_present)
        ),
        TokenDiffClassification::NotDerivable => {
            "no load-bearing tokens supplied: token diff not derivable".to_owned()
        }
    };
    TokenDiffReport {
        tokens,
        oracle_present,
        oracle_missing,
        distilled_present,
        distilled_missing,
        seed_present,
        seed_missing,
        classification,
        reason,
    }
}

fn seed_presence_text(seed_present: &Option<Vec<String>>) -> String {
    match seed_present {
        None => "unknown (no seed text supplied)".to_owned(),
        Some(present) => format!("{} token(s) present in seed text", present.len()),
    }
}

/// One session's post-inclusion action passages for the Q2c
/// acted-on test: the load-bearing tokens the included lesson
/// carried and the agent's action/tool-argument texts after
/// the inclusion, as persisted by a future pilot run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActedOnSession {
    /// Session id (pilot convention, see [`pilot_session_id`]).
    pub session_id: String,
    /// Load-bearing tokens of the included lesson(s).
    pub tokens: Vec<String>,
    /// Action texts after inclusion (tool names + arguments,
    /// written file contents, commands) — never supplied for
    /// the Phase-2 pilot, which persisted no transcripts.
    pub action_texts: Vec<String>,
}

/// Q2c acted-on census. The `Option` counts are `None` (with
/// [`reason`](Self::reason) set) whenever no transcript
/// evidence was supplied — for the Phase-2 pilot that is the
/// only honest answer ([`ACTED_ON_UNAVAILABLE_REASON`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActedOnReport {
    /// Sessions in the input (0 for `None`/empty input).
    pub sessions_total: usize,
    /// Sessions whose post-inclusion actions use ≥1 token;
    /// `None` without transcript evidence.
    pub sessions_with_token_action: Option<usize>,
    /// Sessions with supplied evidence but no token use;
    /// `None` without transcript evidence.
    pub sessions_without_token_action: Option<usize>,
    /// `sessions_with_token_action / sessions_total`;
    /// `None` without evidence or sessions.
    pub acted_share: Option<f64>,
    /// Why the test is unavailable; `None` when computed.
    pub reason: Option<String>,
}

/// Whether one supplied session's post-inclusion actions
/// reference any of its load-bearing tokens (case-insensitive
/// substring over the joined action texts). A session with no
/// tokens cannot have acted on a token: `false`.
#[must_use]
pub fn session_acted_on(session: &ActedOnSession) -> bool {
    if session.tokens.is_empty() {
        return false;
    }
    let joined = session.action_texts.join("\n").to_ascii_lowercase();
    session
        .tokens
        .iter()
        .filter(|t| !t.trim().is_empty())
        .any(|t| joined.contains(&t.trim().to_ascii_lowercase()))
}

/// Q2c acted-on test over transcript passages a future pilot
/// persisted per run (session store + tool arguments; see
/// [`ACTED_ON_UNAVAILABLE_REASON`] for the instrumentation the
/// next pilot must add). `None` (or an empty slice) yields the
/// honest unavailable report — this is the Phase-2 pilot's
/// case, where no transcripts exist.
#[must_use]
pub fn analyze_acted_on(sessions: Option<&[ActedOnSession]>) -> ActedOnReport {
    let sessions = sessions.unwrap_or(&[]);
    if sessions.is_empty() {
        return ActedOnReport {
            sessions_total: 0,
            sessions_with_token_action: None,
            sessions_without_token_action: None,
            acted_share: None,
            reason: Some(ACTED_ON_UNAVAILABLE_REASON.to_owned()),
        };
    }
    let acted = sessions.iter().filter(|s| session_acted_on(s)).count();
    ActedOnReport {
        sessions_total: sessions.len(),
        sessions_with_token_action: Some(acted),
        sessions_without_token_action: Some(sessions.len() - acted),
        acted_share: Some(acted as f64 / sessions.len() as f64),
        reason: None,
    }
}

/// Train-vs-test verdict on the checker-relevant dimension
/// (Q2d, Opus: differ exactly on the tested convention →
/// task-design problem; share the dimension → transfer was
/// possible).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrainTestVerdict {
    /// Every test-checked dimension is also checked in train:
    /// transfer was possible in principle.
    SameDimension,
    /// The test checks a dimension no train instance checks:
    /// train lessons are correct for train and irrelevant for
    /// test — a task-design problem.
    DifferOnCheckedDimension,
    /// Dimensions missing on either side: no diff derivable.
    NotDerivable,
}

/// Q2d train-vs-test checker diff result. Dimensions are the
/// caller's normalized descriptions of what the checker
/// verifies (compared case-insensitively, trimmed, deduped);
/// literal tokens are the instance-specific instantiations
/// (names/paths/values), reported separately because equal
/// dimensions routinely carry different literals per instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrainTestDiffReport {
    /// Normalized train-checker dimensions.
    pub train_dimensions: Vec<String>,
    /// Normalized test-checker dimensions.
    pub test_dimensions: Vec<String>,
    /// Dimensions checked on both sides.
    pub shared_dimensions: Vec<String>,
    /// Dimensions only the test checks (the Q2d gap).
    pub test_only_dimensions: Vec<String>,
    /// Dimensions only train checks.
    pub train_only_dimensions: Vec<String>,
    /// Whether the literal token sets differ (instance names,
    /// paths, values) — expected even on the same dimension.
    pub literal_tokens_differ: bool,
    /// Verdict (see [`TrainTestVerdict`]).
    pub verdict: TrainTestVerdict,
    /// Why this verdict.
    pub reason: String,
}

fn normalize_set(values: &[&str]) -> BTreeSet<String> {
    values
        .iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Q2d diff: compare the dimensions the train-instance
/// checkers verify against the dimensions the test-task
/// checker verifies. `SameDimension` when the test dimensions
/// are a subset of the train dimensions (transfer possible,
/// even if `literal_tokens_differ`); `DifferOnCheckedDimension`
/// when the test checks something train never pressed.
#[must_use]
pub fn diff_train_test(
    train_dimensions: &[&str],
    test_dimensions: &[&str],
    train_literal_tokens: &[&str],
    test_literal_tokens: &[&str],
) -> TrainTestDiffReport {
    let train = normalize_set(train_dimensions);
    let test = normalize_set(test_dimensions);
    let shared: Vec<String> = train.intersection(&test).cloned().collect();
    let test_only: Vec<String> = test.difference(&train).cloned().collect();
    let train_only: Vec<String> = train.difference(&test).cloned().collect();
    let literal_tokens_differ =
        normalize_set(train_literal_tokens) != normalize_set(test_literal_tokens);
    let (verdict, reason) = if train.is_empty() || test.is_empty() {
        (
            TrainTestVerdict::NotDerivable,
            "checker dimensions missing on at least one side: train-vs-test diff not \
             derivable"
                .to_owned(),
        )
    } else if test_only.is_empty() {
        (
            TrainTestVerdict::SameDimension,
            format!(
                "test checker verifies only dimension(s) the train checkers also verify \
                 (shared: {}): transfer was possible in principle; literal tokens \
                 differ: {} (instance names/paths/values routinely differ within one \
                 dimension)",
                shared.join("; "),
                if literal_tokens_differ { "yes" } else { "no" }
            ),
        )
    } else {
        (
            TrainTestVerdict::DifferOnCheckedDimension,
            format!(
                "test checker verifies dimension(s) no train checker verifies ({}): \
                 lessons correct for train are irrelevant for test on exactly the \
                 checked dimension — task-design problem",
                test_only.join("; ")
            ),
        )
    };
    TrainTestDiffReport {
        train_dimensions: train.into_iter().collect(),
        test_dimensions: test.into_iter().collect(),
        shared_dimensions: shared,
        test_only_dimensions: test_only,
        train_only_dimensions: train_only,
        literal_tokens_differ,
        verdict,
        reason,
    }
}
