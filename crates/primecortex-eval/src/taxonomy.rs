//! Deterministic failure taxonomy from turn traces (Opus masterplan
//! 2.5, honestly scoped down to what the trace schema carries).
//!
//! Every episode (one turn: all [`TurnTraceRecord`]s sharing
//! `(session_id, turn_index)`) gets exactly one [`FailureClass`] plus
//! a human-readable reason. The classification is a pure function of
//! the trace fields (`tools` names + `is_error`, `finish_reason`,
//! `step` count) and an optional per-episode [`EpisodeOutcomeHint`]
//! mirroring `TurnOutcome`-style facts the trace does **not** carry.
//! No LLM call, no labeler cost, fully reproducible.
//!
//! # Missing fields (why hints exist)
//!
//! `TurnTraceRecord` deliberately carries no tool arguments, no
//! target paths, no tool-result text or error kind, no verified /
//! scorer outcome, and no stop reason (`loop_guard_stopped`,
//! `quiet_stop`, steps exhausted). Those live on `TurnOutcome` or in
//! the caller's scorer, outside the trace. Where a class definition
//! needs one of them, the classifier uses, in order: the explicit
//! hint field when the caller supplies it, else the documented
//! trace-only approximation named in the reason string. Classes
//! that are only approximable trace-only: `wrong_file` (no target
//! path / error kind), `flaky_verify` (no test identity — matched at
//! verify-tool-name granularity), `gave_up` via quiet stop (no final
//! text — empty-text silence is indistinguishable from a substantive
//! text-only answer), and `loop` (no arguments — same-name repeats
//! may be legitimate different-argument batches).
//!
//! # Precedence (first match wins)
//!
//! 1. `loop` — outcome hint `loop_guard_stopped` (specific terminal
//!    signal; also satisfies the `gave_up` wording, but loop is the
//!    more specific cause).
//! 2. `wrong_file` — hint lists out-of-scope edit/write targets.
//! 3. `gave_up` — hint `quiet_stop` or `steps_exhausted`.
//! 4. `loop` — trace heuristic: longest consecutive same-tool run
//!    reaches the threshold **and** the episode did not end cleanly.
//! 5. `wrong_file` — trace heuristic: the first dispatch is a failed
//!    `fs.write`/`fs.edit` (file-not-found-shaped first error).
//! 6. `flaky_verify` — a verify tool errored in this episode while
//!    the same tool succeeded in another episode of the same session
//!    (or later in this episode), unless an outcome hint verifies
//!    this episode (then the mid-episode error is a recovered error
//!    and rule 8 prices it as costly instead).
//! 7. `tool_error_unrecovered` — the final dispatch is an error in
//!    the final step (no later model step could recover from it).
//! 8. `success_costly` / `success_cheap` — verified by hint, or the
//!    trace-only proxy (clean `stop` after tool use). Costly follows
//!    the pc12 semantics where trace fields allow: steps strictly
//!    over the task-class p50 from the hint, else at/over the
//!    absolute fallback ([`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`]
//!    default), or a recovered tool error. A repeat run at the loop
//!    threshold with a **clean** finish lands here, not in `loop`:
//!    that mirrors pc12, where a loop-guard *nudge* with a clean
//!    finish is a costly success while a guard *abort* is a failure.
//!    Rule 4 therefore requires a non-clean finish, which makes the
//!    `loop` vs `success_costly` ambiguity resolve by finish state.
//! 9. Residual failures: no tool dispatch at all → `misread_spec`;
//!    non-clean finish with suspect evidence exhausted → `gave_up`;
//!    clean finish but the verifier hint says failure and nothing
//!    more specific matched → `misread_spec` (residual bucket, named
//!    as such in the reason).
//!
//! [`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`]: primecortex_core::reflect::COSTLY_SUCCESS_FALLBACK_MIN_STEPS

use crate::scenario::max_consecutive_repeat;
use crate::trace::TurnTraceRecord;
use primecortex_core::agent::LOOP_GUARD_ABORT_AT;
use primecortex_core::reflect::COSTLY_SUCCESS_FALLBACK_MIN_STEPS;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The eight failure-taxonomy classes. Declaration order is the
/// task order (failures first, then the two success classes); the
/// *classification* precedence is documented at module level.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Edit/write landed outside the expected scope, or the episode
    /// opened with a file-not-found-shaped write/edit error.
    WrongFile,
    /// The answer ended without any tool action, or (residual
    /// bucket) ended cleanly while the external verifier reported
    /// failure with no more specific trace signal.
    MisreadSpec,
    /// The same verify tool failed in this episode and passed in
    /// another episode of the same session (tool-name granularity;
    /// the trace carries no test identity).
    FlakyVerify,
    /// Loop-guard/quiet-stop/step-budget ending without success, or
    /// (trace-only) a non-clean ending with no success evidence.
    GaveUp,
    /// Repetition reached the loop threshold: loop-guard abort hint,
    /// or a same-tool run at threshold without a clean finish.
    Loop,
    /// The episode ended with a tool error as its last signal.
    ToolErrorUnrecovered,
    /// Verified (or trace-proxy) success that was expensive: steps
    /// over the pc12 threshold, a recovered tool error, or a
    /// clean-finished repeat run.
    SuccessCostly,
    /// Verified (or trace-proxy) success with no costly signal.
    SuccessCheap,
}

impl FailureClass {
    /// All classes, in declaration order.
    pub const ALL: [Self; 8] = [
        Self::WrongFile,
        Self::MisreadSpec,
        Self::FlakyVerify,
        Self::GaveUp,
        Self::Loop,
        Self::ToolErrorUnrecovered,
        Self::SuccessCostly,
        Self::SuccessCheap,
    ];

    /// Stable snake_case name (also the serde representation).
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::WrongFile => "wrong_file",
            Self::MisreadSpec => "misread_spec",
            Self::FlakyVerify => "flaky_verify",
            Self::GaveUp => "gave_up",
            Self::Loop => "loop",
            Self::ToolErrorUnrecovered => "tool_error_unrecovered",
            Self::SuccessCostly => "success_costly",
            Self::SuccessCheap => "success_cheap",
        }
    }

    /// Restore from [`FailureClass::as_str`]; `None` for unknown names.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.as_str() == name)
    }

    /// Whether this class is a success class (never a failure pool
    /// member — costly successes keep their success classification,
    /// mirroring pc12).
    #[must_use]
    pub const fn is_success(&self) -> bool {
        matches!(self, Self::SuccessCostly | Self::SuccessCheap)
    }
}

/// Episode identity: the grouping key of one turn's trace records.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct EpisodeKey {
    /// Session the turn belongs to.
    pub session_id: String,
    /// 0-based turn index within the session.
    pub turn_index: u64,
}

impl EpisodeKey {
    /// Key for one episode.
    #[must_use]
    pub fn new(session_id: impl Into<String>, turn_index: u64) -> Self {
        Self {
            session_id: session_id.into(),
            turn_index,
        }
    }
}

/// Tunables for the heuristics. Defaults reuse core semantics: the
/// loop threshold is the core loop-guard abort count
/// ([`LOOP_GUARD_ABORT_AT`]) and the costly-step fallback is pc12's
/// absolute floor ([`COSTLY_SUCCESS_FALLBACK_MIN_STEPS`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaxonomyConfig {
    /// Longest consecutive same-tool-name run that counts as a loop
    /// (trace-only approximation: arguments are not in the trace).
    /// Clamped to at least 1 when used.
    pub loop_repeat_threshold: usize,
    /// Absolute step count at/over which a success is costly when
    /// the hint carries no task-class p50 (pc12 fallback rule).
    pub costly_fallback_min_steps: usize,
    /// Tool names treated as verify tools for `flaky_verify`.
    pub verify_tools: Vec<String>,
}

impl Default for TaxonomyConfig {
    fn default() -> Self {
        Self {
            loop_repeat_threshold: LOOP_GUARD_ABORT_AT,
            costly_fallback_min_steps: COSTLY_SUCCESS_FALLBACK_MIN_STEPS,
            verify_tools: vec!["shell.run".to_owned()],
        }
    }
}

/// Per-episode outcome facts that `TurnOutcome`/scorers carry but
/// `TurnTraceRecord` does not. All fields default to "unknown";
/// supply only what the caller genuinely knows. Nothing here is
/// estimated from the trace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeOutcomeHint {
    /// External verifier/scorer verdict for this episode
    /// (`Some(true)` = verified success). Pc12's `verified_success`
    /// additionally requires substance; the trace proxy below
    /// approximates that when this is `None`.
    pub verified_success: Option<bool>,
    /// Core loop guard aborted the turn (`TurnOutcome::loop_guard_stopped`).
    pub loop_guard_stopped: Option<bool>,
    /// Turn ended as a quiet stop (`TurnOutcome::quiet_stop`).
    pub quiet_stop: Option<bool>,
    /// Turn ended because the step/request budget ran out.
    pub steps_exhausted: Option<bool>,
    /// Historical task-class step median (pc12 p50); costly when the
    /// episode's step count is strictly over it.
    pub task_p50_steps: Option<usize>,
    /// Edit/write target paths outside the expected scope, as
    /// determined by the caller (the trace records no paths).
    /// Empty = none reported.
    #[serde(default)]
    pub out_of_scope_targets: Vec<String>,
}

/// One classified episode, with a reference back to its trace records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedEpisode {
    /// Session of the episode.
    pub session_id: String,
    /// Turn index of the episode.
    pub turn_index: u64,
    /// First (smallest) step index in the episode.
    pub first_step: u64,
    /// Last (largest) step index in the episode.
    pub last_step: u64,
    /// Number of trace records (= model steps) in the episode.
    pub step_count: usize,
    /// The assigned class (exactly one per episode).
    pub class: FailureClass,
    /// Human-readable justification citing the deciding trace fields.
    pub reason: String,
}

/// Classification result over a whole record set: per-episode
/// listing plus sparse counts (only observed classes appear, so an
/// empty input yields an empty counts map; use
/// [`TaxonomyReport::count`] for a zero-defaulted lookup).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaxonomyReport {
    /// Episodes sorted by `(session_id, turn_index)`.
    pub episodes: Vec<ClassifiedEpisode>,
    /// Sparse counts per observed class.
    pub counts: BTreeMap<FailureClass, usize>,
}

impl TaxonomyReport {
    /// Episodes assigned to `class`.
    #[must_use]
    pub fn count(&self, class: FailureClass) -> usize {
        self.counts.get(&class).copied().unwrap_or(0)
    }

    /// Total classified episodes (equals `episodes.len()`).
    #[must_use]
    pub fn total_episodes(&self) -> usize {
        self.episodes.len()
    }
}

/// Facts derived from one episode's records (all trace-only).
struct Facts {
    step_count: usize,
    total_tools: usize,
    error_count: usize,
    clean_finish: bool,
    last_finish_reason: String,
    max_repeat_run: usize,
    first_tool_is_failed_write: bool,
    last_tool_error_unrecovered: bool,
    /// Verify-tool names that both errored and succeeded inside
    /// this episode (within-episode flaky signal).
    verify_mixed_within: Vec<String>,
}

fn is_write_tool(name: &str) -> bool {
    matches!(name, "fs.write" | "fs.edit")
}

fn clean_finish_reason(reason: &str) -> bool {
    matches!(reason.trim(), "stop" | "end_turn")
}

fn summarise(records: &[&TurnTraceRecord], cfg: &TaxonomyConfig) -> Facts {
    let mut tool_names: Vec<String> = Vec::new();
    let mut error_count = 0usize;
    let mut first_tool_is_failed_write = false;
    // (record index, is_error) of the most recent dispatch.
    let mut last_tool: Option<(usize, bool)> = None;
    let mut verify_outcomes: BTreeMap<&str, (bool, bool)> = BTreeMap::new();
    for (idx, record) in records.iter().enumerate() {
        for tool in &record.tools {
            if tool_names.is_empty() && is_write_tool(&tool.name) && tool.is_error {
                first_tool_is_failed_write = true;
            }
            if cfg.verify_tools.iter().any(|v| v == &tool.name) {
                let entry = verify_outcomes.entry(tool.name.as_str()).or_default();
                if tool.is_error {
                    entry.0 = true;
                } else {
                    entry.1 = true;
                }
            }
            if tool.is_error {
                error_count += 1;
            }
            last_tool = Some((idx, tool.is_error));
            tool_names.push(tool.name.clone());
        }
    }
    let last_finish_reason = records
        .last()
        .map(|r| r.finish_reason.clone())
        .unwrap_or_default();
    let verify_mixed_within = verify_outcomes
        .into_iter()
        .filter(|(_, (err, ok))| *err && *ok)
        .map(|(name, _)| name.to_owned())
        .collect();
    Facts {
        step_count: records.len(),
        total_tools: tool_names.len(),
        error_count,
        clean_finish: clean_finish_reason(&last_finish_reason),
        last_finish_reason,
        max_repeat_run: max_consecutive_repeat(&tool_names),
        first_tool_is_failed_write,
        // Unrecovered: the final dispatch errored inside the final
        // step, so no later model step saw the error and continued.
        last_tool_error_unrecovered: matches!(last_tool, Some((idx, true)) if idx + 1 == records.len()),
        verify_mixed_within,
    }
}

fn classify_sorted(
    key: &EpisodeKey,
    records: &[&TurnTraceRecord],
    hint: &EpisodeOutcomeHint,
    cfg: &TaxonomyConfig,
    cross_episode_flaky_tools: &[String],
) -> ClassifiedEpisode {
    let facts = summarise(records, cfg);
    let loop_threshold = cfg.loop_repeat_threshold.max(1);
    let (class, reason) =
        classify_with_facts(&facts, hint, cfg, loop_threshold, cross_episode_flaky_tools);
    ClassifiedEpisode {
        session_id: key.session_id.clone(),
        turn_index: key.turn_index,
        first_step: records.first().map(|r| r.step).unwrap_or(0),
        last_step: records.last().map(|r| r.step).unwrap_or(0),
        step_count: facts.step_count,
        class,
        reason,
    }
}

fn classify_with_facts(
    facts: &Facts,
    hint: &EpisodeOutcomeHint,
    cfg: &TaxonomyConfig,
    loop_threshold: usize,
    cross_episode_flaky_tools: &[String],
) -> (FailureClass, String) {
    // 1. Loop-guard abort hint (most specific terminal signal).
    if hint.loop_guard_stopped == Some(true) {
        return (
            FailureClass::Loop,
            "loop-guard stopped the turn (outcome hint); repetition abort is the terminal signal"
                .to_owned(),
        );
    }
    // 2. Caller-reported out-of-scope edit/write targets.
    if !hint.out_of_scope_targets.is_empty() {
        return (
            FailureClass::WrongFile,
            format!(
                "edit/write target(s) outside expected scope: {}",
                hint.out_of_scope_targets.join(", ")
            ),
        );
    }
    // 3. Quiet-stop / step-budget hints without success.
    if hint.quiet_stop == Some(true) {
        return (
            FailureClass::GaveUp,
            "quiet-stop outcome hint: turn ended without executed tools or substance and without success"
                .to_owned(),
        );
    }
    if hint.steps_exhausted == Some(true) {
        return (
            FailureClass::GaveUp,
            "step budget exhausted (outcome hint) without verified success".to_owned(),
        );
    }
    // 4. Trace loop heuristic — only without a clean finish (see
    //    module docs: clean-finished repeats are priced costly in
    //    rule 8, mirroring pc12's nudge-with-clean-finish case).
    if facts.max_repeat_run >= loop_threshold && !facts.clean_finish {
        return (
            FailureClass::Loop,
            format!(
                "longest consecutive same-tool run {} >= loop threshold {} without a clean finish \
                 (trace-only approximation: tool arguments are not recorded)",
                facts.max_repeat_run, loop_threshold
            ),
        );
    }
    // 5. Trace wrong-file heuristic: failed write/edit first.
    if facts.first_tool_is_failed_write {
        return (
            FailureClass::WrongFile,
            "first tool dispatch was a failed fs.write/fs.edit (file-not-found-shaped first \
             error); the trace records no target path or error kind, so this is the documented \
             approximation"
                .to_owned(),
        );
    }
    // 6. Flaky verify (unless this episode is hint-verified).
    if hint.verified_success != Some(true) {
        let mut flaky_tools = facts.verify_mixed_within.clone();
        for tool in cross_episode_flaky_tools {
            if !flaky_tools.contains(tool) {
                flaky_tools.push(tool.clone());
            }
        }
        if !flaky_tools.is_empty() {
            return (
                FailureClass::FlakyVerify,
                format!(
                    "verify tool(s) {} failed here but passed elsewhere in the same session \
                     (trace carries no test identity; matched at tool-name granularity)",
                    flaky_tools.join(", ")
                ),
            );
        }
    }
    // 7. Episode ends on a tool error.
    if facts.last_tool_error_unrecovered {
        return (
            FailureClass::ToolErrorUnrecovered,
            "final tool dispatch errored in the final step; no later model step recovered from it"
                .to_owned(),
        );
    }
    // 8. Success branch (hint-verified, else trace proxy).
    let (verified, verified_source) = match hint.verified_success {
        Some(true) => (true, "verified by outcome hint"),
        Some(false) => (false, "outcome hint reports failure"),
        None => (
            facts.clean_finish && facts.total_tools > 0,
            "trace-only proxy: clean stop after tool use (no verifier field in trace)",
        ),
    };
    if verified {
        let mut costly_signals: Vec<String> = Vec::new();
        match hint.task_p50_steps {
            // Pc12 with history: strictly over the task-class p50.
            Some(p50) => {
                if facts.step_count > p50 {
                    costly_signals.push(format!(
                        "steps {} over task-class p50 {}",
                        facts.step_count, p50
                    ));
                }
            }
            // Pc12 without usable history: absolute fallback floor.
            None => {
                if facts.step_count >= cfg.costly_fallback_min_steps.max(1) {
                    costly_signals.push(format!(
                        "steps {} >= costly fallback {} (no p50 hint)",
                        facts.step_count, cfg.costly_fallback_min_steps
                    ));
                }
            }
        }
        if facts.error_count > 0 {
            costly_signals.push(format!(
                "recovered tool error(s): {} error dispatch(es) before the clean/verified finish",
                facts.error_count
            ));
        }
        if facts.max_repeat_run >= loop_threshold {
            costly_signals.push(format!(
                "same-tool run {} reached the loop threshold {} but the turn finished cleanly \
                 (pc12 loop-guard-hit analogue)",
                facts.max_repeat_run, loop_threshold
            ));
        }
        if costly_signals.is_empty() {
            return (
                FailureClass::SuccessCheap,
                format!("{verified_source}; no costly signal in trace"),
            );
        }
        return (
            FailureClass::SuccessCostly,
            format!("{verified_source}; costly: {}", costly_signals.join("; ")),
        );
    }
    // 9. Residual failures.
    if facts.total_tools == 0 {
        let ending = if facts.clean_finish {
            "ended with a clean stop but without any tool dispatch and without a verified-success hint"
        } else {
            "ended without any tool dispatch, a clean stop, or a verified-success hint"
        };
        return (
            FailureClass::MisreadSpec,
            format!(
                "no tool action: episode {ending} (finish_reason={:?})",
                facts.last_finish_reason
            ),
        );
    }
    if !facts.clean_finish {
        return (
            FailureClass::GaveUp,
            format!(
                "no verified success and no clean finish (finish_reason={:?}); episode trailed off after {} tool dispatch(es)",
                facts.last_finish_reason, facts.total_tools
            ),
        );
    }
    (
        FailureClass::MisreadSpec,
        format!(
            "{verified_source} despite a clean stop after {} tool dispatch(es) and no more \
             specific trace signal (no final tool error, loop, out-of-scope hint, or flaky \
             verify): residual wrong-content/off-topic bucket",
            facts.total_tools
        ),
    )
}

fn sorted_records<'a>(records: &[&'a TurnTraceRecord]) -> Vec<&'a TurnTraceRecord> {
    let mut sorted: Vec<&TurnTraceRecord> = records.to_vec();
    sorted.sort_by_key(|r| r.step);
    sorted
}

/// Classify one episode (all records taken as one turn, sorted by
/// `step`). Returns `None` for an empty record slice. Cross-episode
/// `flaky_verify` evidence needs [`classify_all_with_hints`]; the
/// within-episode mixed verify outcome is detected here too.
#[must_use]
pub fn classify_episode(
    records: &[TurnTraceRecord],
    hint: &EpisodeOutcomeHint,
    cfg: &TaxonomyConfig,
) -> Option<ClassifiedEpisode> {
    if records.is_empty() {
        return None;
    }
    let first = &records[0];
    let key = EpisodeKey::new(first.session_id.clone(), first.turn_index);
    let refs: Vec<&TurnTraceRecord> = records.iter().collect();
    let sorted = sorted_records(&refs);
    Some(classify_sorted(&key, &sorted, hint, cfg, &[]))
}

/// Classify all episodes in `records` (trace-only: no outcome hints).
#[must_use]
pub fn classify_all(records: &[TurnTraceRecord], cfg: &TaxonomyConfig) -> TaxonomyReport {
    classify_all_with_hints(records, &BTreeMap::new(), cfg)
}

/// Classify all episodes in `records`, grouped deterministically by
/// `(session_id, turn_index)` and sorted by `step` within an
/// episode, so input order does not affect the report. `hints` maps
/// episode keys to outcome facts the trace does not carry; episodes
/// without an entry classify trace-only. Empty input yields an
/// empty report (no episodes, empty counts).
#[must_use]
pub fn classify_all_with_hints(
    records: &[TurnTraceRecord],
    hints: &BTreeMap<EpisodeKey, EpisodeOutcomeHint>,
    cfg: &TaxonomyConfig,
) -> TaxonomyReport {
    let mut grouped: BTreeMap<EpisodeKey, Vec<&TurnTraceRecord>> = BTreeMap::new();
    for record in records {
        grouped
            .entry(EpisodeKey::new(
                record.session_id.clone(),
                record.turn_index,
            ))
            .or_default()
            .push(record);
    }
    let default_hint = EpisodeOutcomeHint::default();
    // Cross-episode flaky pre-pass: per (session, verify tool), the
    // episodes where it errored and where it succeeded.
    let mut errored_in: BTreeMap<(String, String), BTreeSet<EpisodeKey>> = BTreeMap::new();
    let mut succeeded_in: BTreeMap<(String, String), BTreeSet<EpisodeKey>> = BTreeMap::new();
    for (key, episode_records) in &grouped {
        for record in episode_records {
            for tool in &record.tools {
                if !cfg.verify_tools.iter().any(|v| v == &tool.name) {
                    continue;
                }
                let bucket = if tool.is_error {
                    &mut errored_in
                } else {
                    &mut succeeded_in
                };
                bucket
                    .entry((key.session_id.clone(), tool.name.clone()))
                    .or_default()
                    .insert(key.clone());
            }
        }
    }
    let mut episodes: Vec<ClassifiedEpisode> = Vec::with_capacity(grouped.len());
    for (key, episode_records) in &grouped {
        let mut flaky_cross: Vec<String> = Vec::new();
        for tool in &cfg.verify_tools {
            let pair = (key.session_id.clone(), tool.clone());
            let errored_here = errored_in.get(&pair).is_some_and(|keys| keys.contains(key));
            let succeeded_elsewhere = succeeded_in
                .get(&pair)
                .is_some_and(|keys| keys.iter().any(|other| other != key));
            if errored_here && succeeded_elsewhere {
                flaky_cross.push(tool.clone());
            }
        }
        let hint = hints.get(key).unwrap_or(&default_hint);
        let sorted = sorted_records(episode_records);
        episodes.push(classify_sorted(key, &sorted, hint, cfg, &flaky_cross));
    }
    let mut counts: BTreeMap<FailureClass, usize> = BTreeMap::new();
    for episode in &episodes {
        *counts.entry(episode.class).or_insert(0) += 1;
    }
    TaxonomyReport { episodes, counts }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_names_roundtrip_and_success_flags() {
        for class in FailureClass::ALL {
            assert_eq!(FailureClass::from_name(class.as_str()), Some(class));
            let expected_success = matches!(
                class,
                FailureClass::SuccessCostly | FailureClass::SuccessCheap
            );
            assert_eq!(class.is_success(), expected_success, "{class:?}");
        }
        assert_eq!(FailureClass::from_name("nope"), None);
        assert_eq!(FailureClass::SuccessCostly.as_str(), "success_costly");
    }

    #[test]
    fn defaults_reuse_core_pc12_and_loop_guard_semantics() {
        let cfg = TaxonomyConfig::default();
        assert_eq!(cfg.loop_repeat_threshold, LOOP_GUARD_ABORT_AT);
        assert_eq!(
            cfg.costly_fallback_min_steps,
            COSTLY_SUCCESS_FALLBACK_MIN_STEPS
        );
        assert_eq!(cfg.verify_tools, vec!["shell.run".to_owned()]);
    }

    #[test]
    fn empty_episode_classifies_to_none() {
        assert_eq!(
            classify_episode(
                &[],
                &EpisodeOutcomeHint::default(),
                &TaxonomyConfig::default()
            ),
            None
        );
    }
}
