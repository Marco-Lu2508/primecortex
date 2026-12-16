//! Runaway aftermath (W5 T33 refactor): honest stops and bounded
//! recoveries after a finished step, extracted from `turn.rs`.
//! Detector/state types live in `runaway.rs` / `runaway_step.rs`.

use primecortex_tools::ToolContext;

use super::runaway_step::SpeculativeHandles;
use super::*;

/// Arguments of [`Agent::runaway_aftermath`]. References are
/// grouped into tuples so the single turn-loop call site stays
/// thin; tuple order is fixed here:
///
/// - `turn`: (history, ctx, step, degenerate_stop)
/// - `outcome`: (text, tools_run, usage accounting, persist_error)
/// - `length`: (calls, speculative handles, step output)
/// - `signal`: (turn_tool_error, user_correction)
/// - `recovered`: (loop_guard_nudged, recovered_tool_error)
/// - `attribution`: (injected ids, playbook ids)
/// - `lessons`: (lesson state, lesson call log)
/// - `stall`: (stall_would_nudge, stall_would_abort)
pub(super) struct RunawayArgs<'a> {
    /// (history, ctx, step, degenerate_stop)
    pub(super) turn: (&'a mut Vec<Message>, &'a ToolContext, usize, bool),
    /// (text, tools_run, usage, persist_error)
    pub(super) outcome: (String, Vec<String>, &'a UsageAccounting, bool),
    /// (calls, speculative handles, step output) — length case.
    pub(super) length: (Vec<ToolCall>, SpeculativeHandles, Option<u32>),
    /// (turn_tool_error, user_correction)
    pub(super) signal: (bool, bool),
    /// (loop_guard_nudged, recovered_tool_error)
    pub(super) recovered: (bool, bool),
    /// (injected ids, playbook ids)
    pub(super) attribution: (&'a [String], &'a [String]),
    /// (lesson state, lesson call log, turn structure)
    pub(super) lessons: (
        &'a LessonTurnState,
        &'a [String],
        &'a crate::agent::lessons::discovered::TurnStructure,
    ),
    /// (stall_would_nudge, stall_would_abort)
    pub(super) stall: (bool, bool),
    /// Live telemetry (recoveries increment through this).
    pub(super) runaway: &'a mut RunawayTelemetry,
}

impl Agent {
    /// Length/degenerate aftermath for one finished step (W5
    /// T33): `None` = recovered, the turn continues with the next
    /// step; `Some(outcome)` = stop the turn honestly.
    ///
    /// Degenerate stop: the kept prefix is already in history and
    /// calls were cleared by `apply_trip`. Length finish: a batch
    /// cut inside tool calls is never executed (handles aborted,
    /// every call closed with the split hint); plain text is kept
    /// and nudged to continue. Both recoveries are bounded by
    /// [`MAX_TRUNCATION_RECOVERIES`] via the live telemetry.
    pub(super) async fn runaway_aftermath(&self, args: RunawayArgs<'_>) -> Option<TurnOutcome> {
        let RunawayArgs {
            turn: (history, ctx, step, degenerate_stop),
            outcome: (text, tools_run, usage, persist_error),
            length: (calls, handles, step_output),
            signal: (turn_tool_error, user_correction),
            recovered: (loop_guard_nudged, recovered),
            attribution: (injected_ids, playbook_ids),
            lessons: (lesson_state, lesson_log, structure),
            stall: (stall_would_nudge, stall_would_abort),
            runaway,
        } = args;
        if degenerate_stop {
            runaway.degenerate_output = true;
            return Some(
                self.finish_runaway_stop(
                    history,
                    ctx,
                    step,
                    text,
                    tools_run,
                    usage,
                    persist_error,
                    turn_tool_error,
                    user_correction,
                    loop_guard_nudged,
                    recovered,
                    injected_ids,
                    playbook_ids,
                    lesson_state,
                    lesson_log,
                    structure,
                    stall_would_nudge,
                    stall_would_abort,
                    runaway,
                )
                .await,
            );
        }
        let exhausted = runaway.truncation_recoveries >= MAX_TRUNCATION_RECOVERIES;
        if !calls.is_empty() {
            for h in handles.into_iter().flatten() {
                h.abort();
            }
            for call in &calls {
                history.push(Message {
                    role: Role::Tool,
                    content: vec![ContentPart::ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: serde_json::json!({
                            "error": truncated_tool_call_text(
                                &call.name,
                                step_output,
                                self.cfg.max_output_tokens,
                            )
                        }),
                        is_error: true,
                    }],
                });
            }
            if !exhausted {
                runaway.truncation_recoveries += 1;
                return None;
            }
        } else if !exhausted {
            runaway.truncation_recoveries += 1;
            history.push(Message::user(truncated_continuation_text(
                step_output,
                self.cfg.max_output_tokens,
            )));
            return None;
        }
        runaway.output_truncated = true;
        Some(
            self.finish_runaway_stop(
                history,
                ctx,
                step,
                text,
                tools_run,
                usage,
                persist_error,
                turn_tool_error,
                user_correction,
                loop_guard_nudged,
                recovered,
                injected_ids,
                playbook_ids,
                lesson_state,
                lesson_log,
                structure,
                stall_would_nudge,
                stall_would_abort,
                runaway,
            )
            .await,
        )
    }

    /// Shared honest-stop tail: sink notify, reflection (failure
    /// signal, never success) and the outcome record. The
    /// `runaway.*` stop flag is set by the caller before calling.
    #[allow(clippy::too_many_arguments)] // mirrors reflect_after_turn inputs
    async fn finish_runaway_stop(
        &self,
        history: &mut [Message],
        ctx: &ToolContext,
        step: usize,
        text: String,
        tools_run: Vec<String>,
        usage: &UsageAccounting,
        persist_error: bool,
        turn_tool_error: bool,
        user_correction: bool,
        loop_guard_nudged: bool,
        recovered_tool_error: bool,
        injected_ids: &[String],
        playbook_ids: &[String],
        lesson_state: &LessonTurnState,
        lesson_log: &[String],
        structure: &crate::agent::lessons::discovered::TurnStructure,
        stall_would_nudge: bool,
        stall_would_abort: bool,
        runaway: &RunawayTelemetry,
    ) -> TurnOutcome {
        let persist_error = persist_error | self.notify_sink(history, ctx, step + 1);
        self.reflect_after_turn(
            history,
            ctx,
            crate::reflect::TurnSignal {
                finished_cleanly: false,
                cancelled: false,
                steps_exhausted: false,
                tool_errors: turn_tool_error,
                tools_executed: tools_run.len(),
                loop_guard_stopped: false,
                quiet_stop: false,
                explicit_outcome: self.cfg.explicit_outcome_signal,
                user_correction,
                steps: step + 1,
                loop_guard_nudged,
                recovered_tool_error,
                task_p50_steps: None,
                verification: self.turn_verification(history),
            },
            injected_ids,
            playbook_ids,
            &lesson_state.rendered,
            lesson_log,
            structure,
        )
        .await;
        TurnOutcome {
            text,
            tools_run,
            steps: step + 1,
            finished_cleanly: false,
            usage: self.fold_subagent_usage(usage.usage()),
            cancelled: false,
            self_refine_rounds: 0,
            quiet_stop: false,
            loop_guard_stopped: false,
            stall_aborted: false,
            stall_would_nudge,
            stall_would_abort,
            budget_exhausted: false,
            persist_error,
            runaway: *runaway,
            ..Default::default()
        }
    }
}
