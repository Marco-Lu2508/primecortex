//! `refine` subcommand: two-phase harness refinement with eval gate.

use super::*;

/// Real held-out gate scorer for `refine --apply` (LEARN-10): runs
/// the `builtin_v2` artifact scenarios (train split, fake scripts
/// stripped via [`primecortex_eval::ArtifactScenario::builtin_v2_for_gate`])
/// through the configured provider against the baseline and
/// candidate system prompts, in fresh temp workspaces with the real
/// tool registry, and averages the file-state check scores. Unlike
/// the old `Scenario::builtin()` text turn ("say ready"), an edit
/// that breaks real task behaviour (wrong/missing files) drops the
/// candidate score and the gate refuses it. With `--fake` the
/// provider cannot judge edits at all, and `--apply` is refused
/// before this scorer runs (see `refine_apply_refusal`).
pub(crate) struct EvalGateScorer {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) scenarios: Vec<primecortex_eval::ArtifactScenario>,
    pub(crate) tools: Arc<ToolRegistry>,
}

#[async_trait::async_trait]
impl primecortex_core::RefineScorer for EvalGateScorer {
    async fn score(
        &self,
        harness: &primecortex_core::HarnessState,
        edit: Option<&primecortex_core::ProposedEdit>,
    ) -> f32 {
        if self.scenarios.is_empty() {
            return 0.0;
        }
        let system = primecortex_core::refine::gate_candidate_system_prompt(harness, edit);
        let cfg = AgentConfig {
            system,
            ..AgentConfig::default()
        };
        let report = primecortex_eval::run_artifact_scenarios(
            Arc::clone(&self.provider),
            Arc::clone(&self.tools),
            cfg,
            &self.scenarios,
            &primecortex_eval::ArtifactBenchOpts::default(),
        )
        .await;
        report.mean_check_score
    }
}

/// Refuse an `--apply` whose gate cannot actually judge the edit
/// (CLI-37): with a fake provider baseline == candidate, so a pass
/// proves nothing — `--apply` requires a real provider, or the
/// explicit `--no-gate` acknowledgement.
#[must_use]
pub(crate) const fn refine_apply_refusal(
    apply: bool,
    gate_is_fake: bool,
    no_gate: bool,
) -> Option<&'static str> {
    if apply && gate_is_fake && !no_gate {
        Some(
            "refusing --apply with a fake provider (the gate cannot judge the edit: baseline == candidate); \
             use a real provider or pass --no-gate explicitly",
        )
    } else {
        None
    }
}

/// `primecortex refine [--focus TEXT] [--apply]` — two-phase harness refinement.
///
/// **Plan** runs one reflector turn over a snapshot of the current
/// harness (proposes the smallest relevant edit, applies nothing).
/// **Default is plan-only**: exit 0 after printing the proposal.
/// Pass `--apply` to run the held-out gate (real eval scenarios over
/// the configured provider; baseline vs candidate) and apply exactly
/// the proposed edit through the audited harness CRUD (trigger
/// `refine:apply`) — a gate reject is audited without ever writing
/// the edit. Without a parseable proposal the command exits 1
/// honestly (nothing applied).
pub(crate) async fn cmd_refine(args: &[String]) -> anyhow::Result<()> {
    // `--no-gate` / `--apply` are scoped to this command (scanned
    // here, not via the shared Flags parser): `--apply` is the
    // explicit opt-in to mutation; without it the command is
    // plan-only. The env opt-out PRIMECORTEX_REFINE_GATE=0 is
    // honoured by core as well and also requires --apply to write.
    let no_gate = args.iter().any(|a| a == "--no-gate");
    let apply = args.iter().any(|a| a == "--apply");
    let filtered: Vec<String> = args
        .iter()
        .filter(|a| *a != "--no-gate" && *a != "--apply")
        .cloned()
        .collect();
    let flags = parse_flags(&filtered)?;
    let dir = data_dir(&flags);
    let harness = primecortex_core::HarnessState::open(&dir)
        .map_err(|e| anyhow::anyhow!("refine: open harness: {e}"))?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let gate_is_fake = provider.slug() == "fake";
    let (tools, _mcp) = registry_with_mcp(&dir).await?;
    let agent = primecortex_core::reflector_agent(provider.clone(), Arc::clone(&tools));
    let cwd = cwd(&flags);
    let ctx = primecortex_tools::ToolContext {
        cwd: cwd.clone(),
        session_id: "refine".to_owned(),
    };
    let mut history: Vec<primecortex_types::Message> = Vec::new();
    let mut refiner = primecortex_core::Refiner::new();
    if no_gate {
        refiner.set_gate_enabled(false);
        println!("[refine:gate] held-out gate disabled (--no-gate)");
    } else {
        // Real gate: eval scenarios over the configured provider.
        // No constant 1.0 — baseline and candidate each run the
        // scenarios for real; with a fake provider the comparison
        // is prompt-insensitive (labelled below, honestly weak).
        refiner = refiner.with_gate_scorer(Arc::new(EvalGateScorer {
            provider: provider.clone(),
            scenarios: primecortex_eval::ArtifactScenario::builtin_v2_for_gate(),
            tools: Arc::clone(&tools),
        }));
    }
    let focus = flags
        .cmd
        .focus
        .clone()
        .unwrap_or_else(|| flags.common.positional.join(" "));
    let focusarg = if focus.trim().is_empty() {
        None
    } else {
        Some(focus.trim().to_owned())
    };
    let plan = refiner
        .plan(&agent, &harness, &mut history, &ctx, focusarg.as_deref())
        .await
        .map_err(|e| anyhow::anyhow!("refine plan: {e}"))?;
    println!("[refine:plan] {}", plan.detail.trim().replace('\n', " | "));
    let Some(edit) = plan.edit.clone() else {
        println!("[refine] no parseable edit proposed — nothing applied (honest no-op)");
        std::process::exit(1);
    };
    println!(
        "[refine:plan] proposed {} {} := {}",
        edit.kind.as_str(),
        edit.key,
        edit.value
    );
    if !apply {
        // Plan-only is the default: mutation requires the explicit
        // --apply opt-in. Nothing was written (audit stays clean).
        println!(
            "[refine] plan-only (default): pass --apply to run the held-out gate and apply this edit"
        );
        return Ok(());
    }
    // CLI-37: refuse BEFORE any mutation when the gate is fake —
    // the warning must not arrive after the edit it warns about.
    if let Some(reason) = refine_apply_refusal(apply, gate_is_fake, no_gate) {
        eprintln!("[refine] {reason}");
        std::process::exit(1);
    }
    let applied = refiner
        .apply_pending(&harness)
        .await
        .map_err(|e| anyhow::anyhow!("refine apply: {e}"))?;
    if let Some(verdict) = &applied.gate {
        println!(
            "[refine:gate] {} baseline {:.2} candidate {:.2} epsilon {:.2}",
            if verdict.accepted {
                "passed"
            } else {
                "REJECTED"
            },
            verdict.baseline,
            verdict.candidate,
            verdict.epsilon
        );
        if gate_is_fake {
            // A fake-provider pass must never look like a real pass:
            // the fake ignores the prompt, so this verdict proves
            // nothing about the edit's semantic effect.
            println!("[refine:gate] weak gate (fake provider — semantic edits not verifiable)");
        }
    }
    println!(
        "[refine:apply] {} (audit: {})",
        applied.detail,
        applied.audit_id.as_deref().unwrap_or("(none)")
    );
    if !applied.applied {
        // Gate reject: a proposal existed but was refused — exit 1
        // honestly (net harness state unchanged, reject audited).
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
#[path = "refine_gate_tests.rs"]
mod gate_tests;

#[cfg(test)]
mod refine_refusal_tests {
    use super::refine_apply_refusal;

    /// CLI-37: fake-provider `--apply` is refused before applying;
    /// plan-only, real-provider, and explicit `--no-gate` pass.
    #[test]
    fn fake_provider_apply_is_refused_before_mutation() {
        assert!(refine_apply_refusal(true, true, false).is_some());
        assert!(refine_apply_refusal(false, true, false).is_none());
        assert!(refine_apply_refusal(true, false, false).is_none());
        assert!(refine_apply_refusal(true, true, true).is_none());
    }
}
