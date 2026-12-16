//! Code Mode [`CallGate`] (finding A3/B1): the agent's real policy
//! applied to tool calls made *inside* `codemode.execute` scripts.
//!
//! Without this gate, inner calls ran via `tool.run()` directly —
//! no rules, no approval, no hooks, no trifecta. The gate wires the
//! same pipeline the turn loop uses, fail-closed at every step:
//!
//! 1. Guardrails decision (step/repeat limits, sensitive paths,
//!    rules deny/ask, `requires_approval` floor, entitled allow).
//! 2. `pre_tool_use` hooks on a blocking thread (`Block` and
//!    `RequireApproval` both honoured).
//! 3. Lethal-trifecta check against the gate's tracked provenance
//!    (seeded private — a user turn is running; untrusted once an
//!    inner untrusted-class call has been authorized).
//! 4. Approval through the agent's approvers (async first, then
//!    sync on a blocking thread), including consumption of a valid
//!    pre-granted bound approval from the guardrails ledger.
//!    No approver wired = deny (fail-closed).
//!
//! Installed by [`Agent::with_codemode_gate`] on the
//! `codemode.execute` tool for every surface that builds agents
//! through the central builders; without it the tools crate refuses
//! inner calls to approval-gated or mutating tools by default.

use primecortex_tools::{CallGate, GateVerdict};
use primecortex_types::{ToolCall, ToolDefinition};
use std::sync::{Arc, Mutex};

use super::*;

/// [`CallGate`] over one agent's guardrails, hooks and approvers.
pub struct AgentCallGate {
    guardrails: crate::guardrails::Guardrails,
    hooks: Arc<dyn crate::HookPipeline>,
    approver: Option<Approver>,
    async_approver: Option<SharedAsyncApprover>,
    session_id: String,
    provenance: Mutex<crate::guardrails::TurnProvenance>,
    /// Registry snapshot for per-tool capability overrides (CORE-13):
    /// inner calls resolve caps exactly like direct calls in the
    /// turn loop, not from the bare definition.
    tools: Arc<primecortex_tools::ToolRegistry>,
    /// Workspace cwd for provenance path classification (CORE-13):
    /// the process cwd at gate construction (the gate is built per
    /// agent, avenues that know a per-turn cwd cannot retarget it —
    /// still strictly better than `""`, against which every path
    /// classified as inside).
    cwd: String,
    /// Per-gate (step, per-signature repeats) counters (CORE-13):
    /// inner calls get real step/repeat facts instead of `(0, 0)`.
    gate_counts: Mutex<GateCounts>,
}

/// `(next step, per-(tool, canonical-args) repeat counts)` for one gate.
type GateCounts = (usize, std::collections::HashMap<(String, String), usize>);

impl AgentCallGate {
    /// Build a gate snapshot from the agent's current policy wiring.
    /// Hooks/approvers are captured at build time (the same values
    /// the turn loop uses); guardrails are cloned (the approval
    /// ledger inside stays shared via its `Arc`).
    #[must_use]
    pub fn new(agent: &Agent, session_id: impl Into<String>) -> Self {
        let mut provenance = crate::guardrails::TurnProvenance::new();
        provenance.mark_private();
        Self {
            guardrails: agent.cfg.guardrails.clone(),
            hooks: agent.hooks.pipeline(),
            approver: agent.approver.clone(),
            async_approver: agent.async_approver.clone(),
            session_id: session_id.into(),
            provenance: Mutex::new(provenance),
            tools: Arc::clone(&agent.tools),
            cwd: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            gate_counts: Mutex::new((0, std::collections::HashMap::new())),
        }
    }

    async fn ask_approvers(&self, def: &ToolDefinition, args: &serde_json::Value) -> bool {
        if self.guardrails.approvals.consume_now(&def.name, args) {
            return true;
        }
        if let Some(approver) = &self.async_approver {
            return approver.approve(&self.session_id, &def.name, args).await;
        }
        let Some(approver) = &self.approver else {
            return false;
        };
        let approver = Arc::clone(approver);
        let tool = def.name.clone();
        let args = args.clone();
        matches!(
            tokio::task::spawn_blocking(move || approver(&tool, &args)).await,
            Ok(true)
        )
    }
}

#[async_trait::async_trait]
impl CallGate for AgentCallGate {
    async fn authorize(&self, def: &ToolDefinition, args: &serde_json::Value) -> GateVerdict {
        // CORE-13: registry-resolved capabilities (per-tool overrides
        // honored, like the turn loop), falling back to the
        // definition-derived class.
        let caps = self
            .tools
            .capabilities(&def.name)
            .unwrap_or_else(|| primecortex_tools::ToolCapabilities::derive_from_definition(def));
        // CORE-13: real step/repeat facts for inner calls.
        let (step, repeats) = {
            let mut counts = self
                .gate_counts
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let sig = (def.name.clone(), crate::guardrails::canonical_args(args));
            let entry = counts.1.entry(sig).or_insert(0);
            let repeats = *entry;
            *entry += 1;
            let step = counts.0;
            counts.0 += 1;
            (step, repeats)
        };
        // 1. Guardrails (rules + sensitive paths + approval floor).
        let needs_approval = match self
            .guardrails
            .decide_with_args(def, Some(args), step, repeats)
        {
            GuardrailDecision::Deny => {
                return GateVerdict::Deny(format!(
                    "denied by guardrails (rules/budget) for `{}`",
                    def.name
                ));
            }
            GuardrailDecision::NeedsApproval => true,
            GuardrailDecision::Allow => false,
        };
        // 2. pre_tool_use hooks on a blocking thread.
        let call = ToolCall {
            id: "codemode-inner".to_owned(),
            name: def.name.clone(),
            arguments: args.clone(),
        };
        let hooks = Arc::clone(&self.hooks);
        let session_id = self.session_id.clone();
        let hook_name = def.name.clone();
        let verdict = tokio::task::spawn_blocking(move || {
            hooks.pre_tool_use(&call, Some(&hook_name), &session_id)
        })
        .await;
        let mut approval_required = needs_approval;
        match verdict {
            Ok(crate::HookVerdict::Block { reason }) => {
                return GateVerdict::Deny(format!("blocked by pre_tool_use hook: {reason}"));
            }
            Ok(crate::HookVerdict::RequireApproval) => approval_required = true,
            Ok(crate::HookVerdict::Allow) => {}
            Err(e) => {
                return GateVerdict::Deny(format!(
                    "pre_tool_use hook join failed (fail-closed): {e}"
                ));
            }
        }
        // 3. Trifecta against the gate's tracked provenance.
        {
            let provenance = self
                .provenance
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match self
                .guardrails
                .trifecta_action_for_caps(&provenance, &def.name, caps)
            {
                crate::guardrails::TrifectaAction::Allow => {}
                crate::guardrails::TrifectaAction::Confirm => approval_required = true,
                crate::guardrails::TrifectaAction::Block(reason) => {
                    return GateVerdict::Deny(format!(
                        "blocked by lethal-trifecta policy: {reason}"
                    ));
                }
            }
            // LEARN-9: inner `memory.add` durable writes after
            // untrusted content cannot be re-marked (this gate returns
            // a verdict, not rewritten args), so they take the inline
            // approval path instead — a human confirms the write.
            if crate::memory_quarantine::memory_add_needs_quarantine(
                &def.name,
                args,
                &provenance,
            ) {
                approval_required = true;
            }
        }
        // Track provenance for later inner calls in this script.
        {
            let mut provenance = self
                .provenance
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            provenance.note_tool_result_with_caps(&def.name, Some(args), &self.cwd, caps);
        }
        // 4. Approval (fail-closed without an approver).
        if approval_required && !self.ask_approvers(def, args).await {
            if self.async_approver.is_none() && self.approver.is_none() {
                return GateVerdict::Deny(
                    super::approval::HEADLESS_APPROVAL_DENIAL_TEXT.to_owned(),
                );
            }
            return GateVerdict::Deny(format!(
                "inner call to `{}` requires approval but none was granted \
                 (no approver approved, or none is wired)",
                def.name
            ));
        }
        GateVerdict::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentConfig;
    use primecortex_provider::Provider;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::{Tool, ToolContext, ToolRegistry};
    use primecortex_types::{Result, ToolOutput};
    use std::sync::Arc;

    /// Synthetic gated/mutating inner tool.
    struct InnerTool {
        name: &'static str,
        approval: bool,
        mutates: bool,
    }

    #[async_trait::async_trait]
    impl Tool for InnerTool {
        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: self.name.to_owned(),
                description: "synthetic inner".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
                requires_approval: self.approval,
                mutates: self.mutates,
            }
        }
        async fn run(
            &self,
            _ctx: &ToolContext,
            _arguments: serde_json::Value,
        ) -> Result<ToolOutput> {
            Ok(ToolOutput::ok(serde_json::json!({"ran": self.name})))
        }
    }

    fn agent_with(tools: ToolRegistry, cfg: AgentConfig) -> Agent {
        let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("x"));
        Agent::new(provider, Arc::new(tools), cfg)
    }

    fn registry_with_inner() -> ToolRegistry {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(InnerTool {
            name: "gated.act",
            approval: true,
            mutates: true,
        }));
        reg.register(Arc::new(InnerTool {
            name: "fs.read",
            approval: false,
            mutates: false,
        }));
        reg
    }

    #[tokio::test]
    async fn gate_denies_gated_inner_without_approver() {
        // Fail-closed: an approval-gated inner call with no approver
        // wired is refused (A3 regression: it used to run freely).
        let agent = agent_with(registry_with_inner(), AgentConfig::default());
        let gate = AgentCallGate::new(&agent, "sess-gate");
        let def = ToolDefinition {
            name: "gated.act".to_owned(),
            description: "d".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: true,
            mutates: true,
        };
        let verdict = gate.authorize(&def, &serde_json::json!({})).await;
        assert!(
            !verdict.is_allow(),
            "gated inner call must be refused: {verdict:?}"
        );
        // Ungated read passes.
        let read_def = ToolDefinition {
            name: "fs.read".to_owned(),
            description: "d".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        };
        assert!(
            gate.authorize(&read_def, &serde_json::json!({"path": "a.txt"}))
                .await
                .is_allow()
        );
    }

    #[tokio::test]
    async fn gate_asks_approver_and_honours_rules_and_hooks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let asked = Arc::new(AtomicUsize::new(0));
        let asked_clone = Arc::clone(&asked);
        let approver: Approver = Arc::new(move |_tool, _args| {
            asked_clone.fetch_add(1, Ordering::SeqCst);
            true
        });
        let agent =
            agent_with(registry_with_inner(), AgentConfig::default()).with_approver(approver);
        let gate = AgentCallGate::new(&agent, "sess-gate");
        let def = ToolDefinition {
            name: "gated.act".to_owned(),
            description: "d".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: true,
            mutates: true,
        };
        assert!(
            gate.authorize(&def, &serde_json::json!({}))
                .await
                .is_allow()
        );
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        // Rules deny beats an approving human.
        let mut cfg = AgentConfig::default();
        cfg.guardrails.rules = Some(
            crate::rules::PolicyRuleSet::from_toml(
                "[[rule]]\ntool = \"gated.act\"\naction = \"deny\"\n",
            )
            .expect("rules"),
        );
        let agent = agent_with(registry_with_inner(), cfg).with_approver(Arc::new(|_, _| true));
        let gate = AgentCallGate::new(&agent, "sess-gate");
        let verdict = gate.authorize(&def, &serde_json::json!({})).await;
        assert!(!verdict.is_allow(), "rules deny must win: {verdict:?}");

        // pre_tool_use hook Block wins over everything.
        struct Blocker;
        impl crate::HookPipeline for Blocker {
            fn pre_tool_use(
                &self,
                _call: &ToolCall,
                _def_name: Option<&str>,
                _session_id: &str,
            ) -> crate::HookVerdict {
                crate::HookVerdict::Block {
                    reason: "no inner calls".to_owned(),
                }
            }
        }
        let agent = agent_with(registry_with_inner(), AgentConfig::default())
            .with_hooks(Arc::new(Blocker))
            .with_approver(Arc::new(|_, _| true));
        let gate = AgentCallGate::new(&agent, "sess-gate");
        let verdict = gate.authorize(&def, &serde_json::json!({})).await;
        assert!(!verdict.is_allow(), "hook block must win: {verdict:?}");
    }

    #[tokio::test]
    async fn builder_installs_gate_on_codemode_execute_end_to_end() {
        // End-to-end (A3): a Rhai script calling an inner tool that
        // the agent's RULES deny must be refused through the gate —
        // without the gate the tools crate would happily run this
        // (approval-free, non-mutating) inner read. The refusal
        // surfaces as a script error; the inner tool never runs.
        let mut reg = registry_with_inner();
        primecortex_tools::register_codemode_tools(&mut reg);
        let mut cfg = AgentConfig::default();
        cfg.guardrails.rules = Some(
            crate::rules::PolicyRuleSet::from_toml(
                "[[rule]]\ntool = \"fs.read\"\npattern = \"secret*\"\naction = \"deny\"\n",
            )
            .expect("rules"),
        );
        let agent = agent_with(reg, cfg).with_codemode_gate("sess-e2e");
        let ctx = ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "sess-e2e".to_owned(),
        };
        let dispatched = agent
            .tools
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "1".to_owned(),
                    name: "codemode.execute".to_owned(),
                    arguments: serde_json::json!({
                        "code": "invoke(\"fs.read\", #{path: \"secret.txt\"})"
                    }),
                },
            )
            .await;
        let text = match &dispatched {
            Ok(out) => serde_json::to_string(&out.content).unwrap_or_default(),
            Err(e) => e.to_string(),
        };
        assert!(
            text.contains("denied") || text.contains("guardrails"),
            "rules-denied inner call must be refused end-to-end: {text}"
        );
        if let Ok(out) = &dispatched {
            assert!(out.is_error, "refusal must not look like success: {text}");
        }
    }

    #[tokio::test]
    async fn gate_applies_repeat_limit_to_inner_calls() {
        // CORE-13 regression: the gate decided with (step=0, repeats=0)
        // forever, so a script could repeat the same inner call up to
        // the script cap with no repeat guard. With max_repeats=2 the
        // third identical inner call must be denied.
        let mut cfg = AgentConfig::default();
        cfg.guardrails.max_repeats = 2;
        let agent = agent_with(registry_with_inner(), cfg);
        let gate = AgentCallGate::new(&agent, "sess-repeat");
        let read_def = ToolDefinition {
            name: "fs.read".to_owned(),
            description: "d".to_owned(),
            parameters: serde_json::json!({}),
            requires_approval: false,
            mutates: false,
        };
        for i in 0..2 {
            assert!(
                gate.authorize(&read_def, &serde_json::json!({"path": "a.txt"}))
                    .await
                    .is_allow(),
                "call {i} within repeat limit must pass"
            );
        }
        let third = gate
            .authorize(&read_def, &serde_json::json!({"path": "a.txt"}))
            .await;
        assert!(
            !third.is_allow(),
            "third identical inner call must hit the repeat limit: {third:?}"
        );
    }
}
