//! `refine` subcommand: two-phase harness refinement with eval gate.

use super::*;

/// Real held-out gate scorer for `refine --apply`: runs the
/// primecortex-eval builtin scenarios through the configured
/// provider (same provider family as the reflector turn) against
/// the baseline and candidate system prompts and averages
/// `Scenario::score`. With `--fake` the provider ignores prompts,
/// so baseline == candidate — the CLI labels that state honestly
/// as a weak gate instead of dressing it up as a real pass.
pub(crate) struct EvalGateScorer {
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) scenarios: Vec<Scenario>,
    pub(crate) cwd: String,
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
        let agent = Agent::new(
            self.provider.clone(),
            Arc::new(ToolRegistry::new()),
            AgentConfig {
                system,
                ..AgentConfig::default()
            },
        );
        let ctx = ToolContext {
            cwd: self.cwd.clone(),
            session_id: "refine-gate".to_owned(),
        };
        let mut total = 0.0f32;
        for scenario in &self.scenarios {
            let mut history: Vec<Message> = Vec::new();
            match agent
                .run_turn(&mut history, scenario.prompt.clone(), &ctx)
                .await
            {
                Ok(outcome) => {
                    total += scenario.score(&history, &outcome.text, &outcome.tools_run);
                }
                Err(_) => {
                    // A failed scenario turn scores 0 — the gate
                    // fails closed instead of skipping evidence.
                }
            }
        }
        total / self.scenarios.len() as f32
    }
}

/// Whether `--apply` must be refused because the held-out gate
/// runs on a fake provider (LEARN-10): the fake ignores prompts,
/// so baseline == candidate == 1.0 for ANY edit — a pass proves
/// nothing. Fails closed (refuse) unless the user explicitly
/// opted out of the gate with `--no-gate`.
fn refine_fake_gate_blocks_apply(apply: bool, gate_is_fake: bool, no_gate: bool) -> bool {
    apply && gate_is_fake && !no_gate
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
    let agent = primecortex_core::reflector_agent(provider.clone(), tools);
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
            scenarios: Scenario::builtin(),
            cwd: cwd.clone(),
        }));
    }
    let focus = flags
        .focus
        .clone()
        .unwrap_or_else(|| flags.positional.join(" "));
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
    if refine_fake_gate_blocks_apply(apply, gate_is_fake, no_gate) {
        // LEARN-10 fail-closed: a fake-provider gate must never
        // pass --apply (it proves nothing about the edit). Nothing
        // is written; the user can configure a real provider or
        // pass --no-gate to bypass the gate explicitly.
        println!(
            "[refine:gate] REFUSED: fake provider gate proves nothing (baseline == candidate) \
             — refusing --apply; use a real provider or pass --no-gate explicitly"
        );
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
mod tests {
    use super::refine_fake_gate_blocks_apply;

    // LEARN-10: a fake-provider gate can never pass `--apply` — the
    // fake ignores prompts, so baseline == candidate proves nothing.
    // An explicit `--no-gate` opt-out stays the user's own choice.
    #[test]
    fn fake_gate_blocks_apply_unless_no_gate() {
        assert!(refine_fake_gate_blocks_apply(true, true, false));
        assert!(!refine_fake_gate_blocks_apply(true, true, true));
        assert!(!refine_fake_gate_blocks_apply(true, false, false));
        assert!(!refine_fake_gate_blocks_apply(false, true, false));
    }
}
