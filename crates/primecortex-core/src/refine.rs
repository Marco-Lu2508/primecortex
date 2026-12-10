//! `/refine` pipeline (Prime two-phase refine, adapted honestly).
//!
//! **Plan phase** runs as its own agent turn with the *reflector*
//! role: the system prompt asks the model to propose the **smallest
//! relevant edit** to one harness component — nothing is applied.
//! The turn's text is parsed for a structured proposal
//! ([`ProposedEdit`]: component kind + key + replacement text +
//! rationale) in a `REFINE-EDIT:` block; without a parseable block
//! the plan phase reports honestly "no edit proposed" and applies
//! nothing.
//!
//! **Apply phase** runs at the next *turn boundary* (the caller's
//! next turn): [`Refiner::apply_pending`] applies exactly the
//! proposed edit through the audited harness CRUD (trigger
//! `"refine:apply"`), so the audit log shows both phases. Between
//! plan and apply the proposal sits in memory on the [`Refiner`].
//!
//! Honest limits: the plan parser is strict (an unparseable reply
//! proposes nothing — no guessing); apply uses create-or-update
//! semantics and cannot target the immutable base prompt (the
//! harness refuses `BasePrompt` on every path); a pending proposal
//! is single-process memory (a restart drops it — the audit log
//! still records the plan attempt via the proposal text).

use crate::harness::{ComponentKind, HarnessState};
use crate::{Agent, AgentConfig, TurnOutcome};
use primecortex_tools::ToolContext;
use primecortex_types::{Message, Result};
use std::sync::Arc;

/// One proposed harness edit (output of the plan phase).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedEdit {
    /// Component to edit (never `BasePrompt` — refused at parse).
    pub kind: ComponentKind,
    /// Entry key inside the component.
    pub key: String,
    /// Replacement text (the full new value).
    pub value: String,
    /// Model-stated rationale (may be empty).
    pub rationale: String,
}

/// Which refine phase produced an outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefinePhase {
    /// Plan proposed (or declined to propose) an edit.
    Plan,
    /// Apply executed the pending edit (or found none).
    Apply,
}

/// Outcome of a refine phase call.
#[derive(Debug, Clone)]
pub struct RefineOutcome {
    /// Phase that ran.
    pub phase: RefinePhase,
    /// Proposed edit (plan: parsed or `None` when the model proposed
    /// nothing parseable; apply: the edit that was applied).
    pub edit: Option<ProposedEdit>,
    /// Was anything mutated? (Plan never mutates.)
    pub applied: bool,
    /// Audit id of the apply mutation (`None` for plan / no-op apply).
    pub audit_id: Option<String>,
    /// Raw model text / status detail.
    pub detail: String,
}

/// System prompt for the reflector (plan-phase) agent.
pub const REFLECTOR_SYSTEM: &str = "You are a harness reflector. A user may ask to refine one part of your own operating harness (prompt notes, memory, skills, or subagent goals). Propose the SMALLEST relevant edit only — never rewrite everything, never propose changing the base system prompt (it is immutable). Reply with exactly one block:\nREFINE-EDIT:\nkind: <prompt_notes|memory|skills|subagents>\nkey: <entry key>\nvalue: <full replacement text>\nrationale: <one line>\nEND-REFINE-EDIT\nIf no edit is warranted, reply with exactly: NO-EDIT";

/// Holds at most one pending proposal between plan and apply.
#[derive(Debug, Default)]
pub struct Refiner {
    pending: Option<ProposedEdit>,
    /// Text the plan phase produced (for audit/display).
    last_plan_text: String,
}

impl Refiner {
    /// A fresh refiner with nothing pending.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The pending proposal, if any.
    #[must_use]
    pub fn pending(&self) -> Option<&ProposedEdit> {
        self.pending.as_ref()
    }

    /// Run the **plan phase**: one reflector turn (no mutation).
    ///
    /// `focus` optionally narrows the reflection (CLI `--focus`).
    /// The parsed proposal (if any) becomes pending for
    /// [`apply_pending`](Self::apply_pending).
    pub async fn plan(
        &mut self,
        agent: &Agent,
        history: &mut Vec<Message>,
        ctx: &ToolContext,
        focus: Option<&str>,
    ) -> Result<RefineOutcome> {
        let prompt = match focus.filter(|f| !f.trim().is_empty()) {
            Some(f) => {
                format!("Reflect on the harness and propose the smallest relevant edit. Focus: {f}")
            }
            None => "Reflect on the harness and propose the smallest relevant edit.".to_owned(),
        };
        let out: TurnOutcome = agent.run_turn(history, prompt, ctx).await?;
        self.last_plan_text.clone_from(&out.text);
        let edit = parse_proposed_edit(&out.text);
        self.pending = edit.clone();
        Ok(RefineOutcome {
            phase: RefinePhase::Plan,
            edit,
            applied: false,
            audit_id: None,
            detail: out.text,
        })
    }

    /// Run the **apply phase** at a turn boundary: apply the pending
    /// edit exactly as proposed (audited, trigger `"refine:apply"`).
    /// No pending proposal ⇒ honest no-op (`applied: false`).
    pub fn apply_pending(&mut self, harness: &HarnessState) -> Result<RefineOutcome> {
        let Some(edit) = self.pending.take() else {
            return Ok(RefineOutcome {
                phase: RefinePhase::Apply,
                edit: None,
                applied: false,
                audit_id: None,
                detail: "no pending proposal (run the plan phase first)".to_owned(),
            });
        };
        let entry = apply_edit(harness, &edit, "refine:apply")?;
        Ok(RefineOutcome {
            phase: RefinePhase::Apply,
            edit: Some(edit),
            applied: true,
            audit_id: Some(entry.id.clone()),
            detail: format!("applied and audited as {}", entry.id),
        })
    }

    /// Last plan-phase model text (never mutated state).
    #[must_use]
    pub fn last_plan_text(&self) -> &str {
        &self.last_plan_text
    }
}

/// Apply one edit through the harness CRUD with create-or-update
/// semantics (audited). The base prompt is refused by the harness.
pub fn apply_edit(
    harness: &HarnessState,
    edit: &ProposedEdit,
    trigger: &str,
) -> Result<crate::harness::AuditEntry> {
    if harness.read(edit.kind, &edit.key)?.is_some() {
        harness.update(edit.kind, &edit.key, &edit.value, trigger)
    } else {
        harness.create(edit.kind, &edit.key, &edit.value, trigger)
    }
}

/// Parse a `REFINE-EDIT:` block out of reflector text. Strict: a
/// missing block, unknown kind, `base_prompt` kind, or empty
/// key/value yields `None` (honest "no edit proposed", never a guess).
pub fn parse_proposed_edit(text: &str) -> Option<ProposedEdit> {
    let start = text.find("REFINE-EDIT:")?;
    let rest = &text[start + "REFINE-EDIT:".len()..];
    let end = rest.find("END-REFINE-EDIT")?;
    let block = &rest[..end];
    let mut kind = None;
    let mut key = String::new();
    let mut value = String::new();
    let mut rationale = String::new();
    for line in block.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        match k.trim().to_ascii_lowercase().as_str() {
            "kind" => kind = ComponentKind::parse(v.trim()),
            "key" => key = v.trim().to_owned(),
            "value" => value = v.trim().to_owned(),
            "rationale" => rationale = v.trim().to_owned(),
            _ => {}
        }
    }
    let kind = kind?;
    if kind == ComponentKind::BasePrompt || key.is_empty() || value.is_empty() {
        return None;
    }
    Some(ProposedEdit {
        kind,
        key,
        value,
        rationale,
    })
}

/// Build a one-shot reflector [`Agent`] (plan phase) over `provider`.
pub fn reflector_agent(
    provider: Arc<dyn primecortex_provider::Provider>,
    tools: Arc<primecortex_tools::ToolRegistry>,
) -> Agent {
    Agent::new(
        provider,
        tools,
        AgentConfig {
            system: REFLECTOR_SYSTEM.to_owned(),
            ..AgentConfig::default()
        },
    )
}

/// Convenience: plan + parse in two calls (used by the CLI and tests).
/// Returns the outcome; the proposal stays pending on `refiner`.
pub async fn plan_refine_edit(
    refiner: &mut Refiner,
    agent: &Agent,
    history: &mut Vec<Message>,
    ctx: &ToolContext,
    focus: Option<&str>,
) -> Result<RefineOutcome> {
    refiner.plan(agent, history, ctx, focus).await
}

/// Append current prompt notes to a system prompt (the way ρ edits
/// reach the model honestly: as visible context, labelled as notes).
/// Returns `system` unchanged when there are no notes.
#[must_use]
pub fn prompt_with_harness_notes(system: &str, harness: &HarnessState) -> String {
    let Ok(slugs) = harness.list_prompt_notes() else {
        return system.to_owned();
    };
    if slugs.is_empty() {
        return system.to_owned();
    }
    let mut out = format!("{system}\n\n[harness prompt notes]");
    for slug in &slugs {
        if let Ok(Some(text)) = harness.read_prompt_note(slug) {
            out.push_str(&format!("\n- {slug}: {}", text.trim()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::HarnessState;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::ToolRegistry;

    fn ctx() -> ToolContext {
        ToolContext {
            cwd: "/tmp".to_owned(),
            session_id: "refine-test".to_owned(),
        }
    }

    fn reflector_with(text: &str) -> Agent {
        reflector_agent(
            Arc::new(FakeProvider::text_only(text.to_owned())),
            Arc::new(ToolRegistry::new()),
        )
    }

    fn tmp_harness(tag: &str) -> (std::path::PathBuf, HarnessState) {
        let dir = std::env::temp_dir().join(format!(
            "pc-refine-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let state = HarnessState::open(&dir).expect("open harness");
        (dir, state)
    }

    const GOOD_PLAN: &str = "REFINE-EDIT:\nkind: memory\nkey: style\nvalue: prefer short answers\nrationale: user asked for brevity\nEND-REFINE-EDIT";

    #[tokio::test]
    async fn plan_proposes_apply_mutates_audit_shows_both_phases() {
        let (dir, harness) = tmp_harness("both");
        let agent = reflector_with(GOOD_PLAN);
        let mut refiner = Refiner::new();
        let mut history = Vec::new();
        let plan = refiner
            .plan(&agent, &mut history, &ctx(), Some("be briefer"))
            .await
            .expect("plan");
        assert_eq!(plan.phase, RefinePhase::Plan);
        assert!(!plan.applied, "plan must never mutate");
        let edit = plan.edit.expect("edit proposed");
        assert_eq!(edit.kind, ComponentKind::Memory);
        assert_eq!(edit.key, "style");
        assert_eq!(edit.value, "prefer short answers");
        // Nothing written yet.
        assert_eq!(harness.read_memory("style").expect("read"), None);
        // Apply at the turn boundary: exactly the proposed edit.
        let applied = refiner.apply_pending(&harness).expect("apply");
        assert_eq!(applied.phase, RefinePhase::Apply);
        assert!(applied.applied);
        assert!(applied.audit_id.is_some());
        assert_eq!(
            harness.read_memory("style").expect("read"),
            Some("prefer short answers".to_owned())
        );
        // Audit shows the apply; the plan text is preserved on the refiner.
        let log = harness.audit_log().expect("audit");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].trigger, "refine:apply");
        assert_eq!(log[0].after.as_deref(), Some("prefer short answers"));
        assert!(refiner.last_plan_text().contains("REFINE-EDIT"));
        // Second apply is an honest no-op (proposal consumed).
        let again = refiner.apply_pending(&harness).expect("apply again");
        assert!(!again.applied);
        assert_eq!(harness.audit_log().expect("audit").len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plan_without_block_proposes_nothing_and_applies_nothing() {
        let (dir, harness) = tmp_harness("noedit");
        let agent = reflector_with("NO-EDIT");
        let mut refiner = Refiner::new();
        let mut history = Vec::new();
        let plan = refiner
            .plan(&agent, &mut history, &ctx(), None)
            .await
            .expect("plan");
        assert!(plan.edit.is_none());
        let applied = refiner.apply_pending(&harness).expect("apply");
        assert!(!applied.applied);
        assert!(harness.audit_log().expect("audit").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parser_rejects_base_prompt_and_garbage() {
        // Base-prompt edits are refused at parse time.
        let base_plan = "REFINE-EDIT:\nkind: base_prompt\nkey: x\nvalue: y\nEND-REFINE-EDIT";
        assert!(parse_proposed_edit(base_plan).is_none());
        // Missing fields / garbage propose nothing.
        assert!(parse_proposed_edit("just chatting").is_none());
        assert!(
            parse_proposed_edit("REFINE-EDIT:\nkind: bogus\nkey: k\nvalue: v\nEND-REFINE-EDIT")
                .is_none()
        );
        assert!(
            parse_proposed_edit("REFINE-EDIT:\nkind: memory\nkey: \nvalue: v\nEND-REFINE-EDIT")
                .is_none()
        );
        // A valid block parses exactly.
        let edit = parse_proposed_edit(GOOD_PLAN).expect("good block");
        assert_eq!(edit.kind, ComponentKind::Memory);
        assert_eq!(edit.rationale, "user asked for brevity");
    }

    #[test]
    fn harness_notes_reach_the_prompt_labelled() {
        let (dir, harness) = tmp_harness("notes");
        harness
            .create_prompt_note("style", "be terse", "cli")
            .expect("note");
        let system = prompt_with_harness_notes("BASE", &harness);
        assert!(system.starts_with("BASE"));
        assert!(system.contains("[harness prompt notes]"));
        assert!(system.contains("be terse"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
