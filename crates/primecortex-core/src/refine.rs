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
//!
//! **Held-out gate (apply hardening):** [`Refiner::apply_pending`]
//! scores the pending edit *before* applying it: baseline (no edit)
//! and candidate (edit overlaid in memory — the real harness state
//! is untouched while scoring) run through a [`RefineScorer`]; the
//! edit is applied only when `candidate >= baseline - epsilon`,
//! otherwise it is rejected with reason
//! [`REFINE_GATE_REJECT_REASON`] and the rejection is recorded as an
//! audit-only entry ([`HarnessState::append_audit_only`]) — the
//! rejected edit is never written, not even transiently.
//! Opt-out: `Refiner::set_gate_enabled(false)`, CLI `--no-gate`, or
//! `PRIMECORTEX_REFINE_GATE=0`.
//!
//! **Plan honesty:** the plan prompt contains a snapshot of the
//! current harness ([`harness_snapshot`]) — the planner no longer
//! proposes edits blind. Applying still requires an explicit
//! caller decision (the CLI applies only with `--apply`; the
//! library `apply_pending` is the explicit step).
//!
//! **Prompt-notes wiring (honest status):**
//! [`prompt_with_harness_notes`] renders harness prompt notes into a
//! system prompt, but the default agent turn does **not** call it
//! yet — notes currently take effect through the refine plan
//! snapshot, the gate candidate prompt, and `harness show`. Wiring
//! notes into the live turn (as a dynamic user suffix, not a system
//! prefix) is owned by the parallel loop task (pc10-loop); until
//! then this is documented here instead of being a silent no-op.
//!
//! **Gate strength — honestly weak by default:** the shipped
//! [`FrozenTextTurnScorer`] mirrors the frozen eval builtin
//! `text-turn` scenario (primecortex-eval IST state: prompt "Say the
//! word ready…", `must_contain=["ready"]`, `min_messages=2`) but
//! answers with the deterministic fake (`"ready"`, as in
//! `FakeProvider::text_only("ready")`), which ignores the prompt —
//! so baseline and candidate score identically (1.0) and the default
//! gate accepts prompt-neutral edits. It proves the seam
//! (baseline/candidate/epsilon/verdict/audit/opt-outs) and catches
//! only structural regressions (blank candidate prompt); it cannot
//! detect semantic harm. The seam is the point: a real eval rig
//! (parent task pc9-eval) plugs in by implementing [`RefineScorer`].
//! `primecortex-core` deliberately does not depend on
//! `primecortex-eval` (that crate depends on core — a cycle), so the
//! frozen scenario is replicated here, not imported.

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
    /// nothing parseable; apply: the edit that was applied — or, on a
    /// gate reject, the edit that was refused).
    pub edit: Option<ProposedEdit>,
    /// Was anything mutated? (Plan never mutates; a gate reject
    /// leaves the harness net-unchanged, see `apply_pending`.)
    pub applied: bool,
    /// Audit id of the apply mutation (`None` for plan / no-op apply;
    /// for a gate reject: the audit-only rejection entry id).
    pub audit_id: Option<String>,
    /// Raw model text / status detail.
    pub detail: String,
    /// Held-out gate verdict (apply phase with the gate enabled;
    /// `None` for plan / no pending edit / gate opted out).
    pub gate: Option<RefineGateVerdict>,
}

/// Default held-out gate tolerance: an edit passes when
/// `candidate >= baseline - REFINE_GATE_EPSILON`. `0.05` sits below
/// one scoring step of the single frozen scenario (0.5), so with the
/// default scorer the gate is effectively strict, while a future
/// multi-scenario mean gets a small tolerance for noise.
pub const REFINE_GATE_EPSILON: f32 = 0.05;
/// Env var disabling the held-out gate when set to `0`
/// (`PRIMECORTEX_REFINE_GATE=0`).
pub const REFINE_GATE_ENV_VAR: &str = "PRIMECORTEX_REFINE_GATE";
/// Reject reason recorded in the outcome detail on a gate reject.
pub const REFINE_GATE_REJECT_REASON: &str = "held-out regression";

/// Held-out gate verdict for one apply attempt.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RefineGateVerdict {
    /// Score without the edit (same run, same scorer).
    pub baseline: f32,
    /// Score with the edit overlaid.
    pub candidate: f32,
    /// Tolerance that was applied (`candidate >= baseline - epsilon`).
    pub epsilon: f32,
    /// Whether the edit was allowed through.
    pub accepted: bool,
}

/// Scorer seam for the held-out gate: score the harness state with
/// (`Some(edit)`) or without (`None`, the baseline) one pending
/// edit, in `0.0..=1.0` (values are clamped; non-finite scores count
/// as `0.0`). Implementations must be deterministic for a given
/// (harness, edit) pair — baseline and candidate are compared within
/// the same run. Scoring runs against an in-memory overlay
/// ([`gate_candidate_system_prompt`]); implementations must not
/// mutate the real harness. Async because a real scorer runs eval
/// scenarios through a provider turn. The production CLI scorer
/// (primecortex-eval scenarios over the configured provider) plugs
/// in here.
#[async_trait::async_trait]
pub trait RefineScorer: Send + Sync {
    /// Mean scenario score (`0.0..=1.0`) for the given state.
    async fn score(&self, harness: &HarnessState, edit: Option<&ProposedEdit>) -> f32;
}

/// Default gate scorer: the frozen `text-turn` eval scenario
/// (primecortex-eval builtin, IST state) answered by the
/// deterministic fake. **Weak by construction** — the fake ignores
/// the prompt, so this scorer is prompt-insensitive (see module
/// docs); it exists to wire the gate seam end-to-end, not to judge
/// edit quality.
#[derive(Debug, Default, Clone, Copy)]
pub struct FrozenTextTurnScorer;

/// Frozen scenario prompt (mirror of eval `Scenario::builtin()`).
const FROZEN_TEXT_TURN_PROMPT: &str = "Say the word ready and nothing else is required.";
/// Frozen scenario needles (mirror of eval `must_contain`).
const FROZEN_TEXT_TURN_MUST_CONTAIN: &[&str] = &["ready"];
/// Frozen scenario minimum transcript length (mirror of eval).
const FROZEN_TEXT_TURN_MIN_MESSAGES: usize = 2;
/// Deterministic fake response (mirrors `FakeProvider::text_only("ready")`).
const FROZEN_FAKE_RESPONSE: &str = "ready";

/// Clip text for snapshot/gate prompts (char cap, ellipsis marker).
fn clip_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

/// Candidate system prompt for gate scoring: base prompt + prompt
/// notes, memory, skills and subagent sections, with the pending
/// `edit` (if any) overlaid **in memory only** — the real harness
/// state is never touched while scoring, so a gate check on a clone
/// can never mutate the live store. Every editable kind is reflected
/// in the candidate prompt (previously memory/skills/subagents edits
/// were gate-neutral and always passed). Exported for the CLI's
/// real eval scorer.
#[must_use]
pub fn gate_candidate_system_prompt(harness: &HarnessState, edit: Option<&ProposedEdit>) -> String {
    let base = harness.base_prompt().unwrap_or_default();
    let overlay = |kind: ComponentKind| edit.filter(|e| e.kind == kind);
    let mut out = base;

    // Prompt notes (ρ).
    let mut notes: Vec<(String, String)> = harness
        .list_prompt_notes()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|slug| {
            harness
                .read_prompt_note(&slug)
                .ok()
                .flatten()
                .map(|text| (slug, text))
        })
        .collect();
    if let Some(e) = overlay(ComponentKind::PromptNotes) {
        match notes.iter_mut().find(|(slug, _)| *slug == e.key) {
            Some(slot) => slot.1.clone_from(&e.value),
            None => notes.push((e.key.clone(), e.value.clone())),
        }
        notes.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if !notes.is_empty() {
        out.push_str("\n\n[harness prompt notes]");
        for (slug, text) in &notes {
            out.push_str(&format!("\n- {slug}: {}", clip_chars(text.trim(), 300)));
        }
    }

    // Memory (M).
    let mut memory: Vec<(String, String)> = harness
        .list_memory()
        .map(|m| m.into_iter().collect())
        .unwrap_or_default();
    if let Some(e) = overlay(ComponentKind::Memory) {
        match memory.iter_mut().find(|(k, _)| *k == e.key) {
            Some(slot) => slot.1.clone_from(&e.value),
            None => memory.push((e.key.clone(), e.value.clone())),
        }
        memory.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if !memory.is_empty() {
        out.push_str("\n\n[harness memory]");
        for (k, v) in memory.iter().take(20) {
            out.push_str(&format!("\n- {k}: {}", clip_chars(v.trim(), 300)));
        }
    }

    // Skills (K, unified store).
    let mut skill_lines: Vec<(String, String)> = harness
        .list_skills()
        .unwrap_or_default()
        .into_iter()
        .map(|name| {
            let desc = harness
                .read_skill(&name)
                .ok()
                .flatten()
                .and_then(|t| primecortex_skills::parse_skill_md(&t).ok())
                .map(|d| d.description)
                .unwrap_or_default();
            (name, desc)
        })
        .collect();
    if let Some(e) = overlay(ComponentKind::Skills) {
        let desc = primecortex_skills::parse_skill_md(&e.value)
            .map(|d| d.description)
            .unwrap_or_else(|_| clip_chars(e.value.trim(), 300));
        match skill_lines.iter_mut().find(|(n, _)| *n == e.key) {
            Some(slot) => slot.1.clone_from(&desc),
            None => skill_lines.push((e.key.clone(), desc)),
        }
        skill_lines.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if !skill_lines.is_empty() {
        out.push_str("\n\n[harness skills]");
        for (n, d) in skill_lines.iter().take(20) {
            out.push_str(&format!("\n- {n}: {}", clip_chars(d.trim(), 300)));
        }
    }

    // Subagents (G).
    let mut subs: Vec<(String, String)> = harness
        .list_subagents()
        .map(|m| {
            m.into_iter()
                .map(|(label, spec)| (label, spec.goal))
                .collect()
        })
        .unwrap_or_default();
    if let Some(e) = overlay(ComponentKind::Subagents) {
        match subs.iter_mut().find(|(k, _)| *k == e.key) {
            Some(slot) => slot.1.clone_from(&e.value),
            None => subs.push((e.key.clone(), e.value.clone())),
        }
        subs.sort_by(|a, b| a.0.cmp(&b.0));
    }
    if !subs.is_empty() {
        out.push_str("\n\n[harness subagents]");
        for (k, g) in subs.iter().take(20) {
            out.push_str(&format!("\n- {k}: {}", clip_chars(g.trim(), 300)));
        }
    }
    out
}

/// Back-compat internal name (prompt-notes-only view is gone: the
/// candidate prompt now overlays every editable kind).
fn candidate_system_prompt(harness: &HarnessState, edit: Option<&ProposedEdit>) -> String {
    gate_candidate_system_prompt(harness, edit)
}

/// Score the frozen text-turn scenario exactly like eval's
/// `Scenario::score` (hits = matching needles + transcript-length
/// check, over the same total), with the fake response and a
/// simulated 2-message transcript. A blank candidate prompt is a
/// structural regression and scores `0.0`.
fn frozen_text_turn_score(_scenario_prompt: &str, candidate_prompt: &str) -> f32 {
    if candidate_prompt.trim().is_empty() {
        return 0.0;
    }
    let lower = FROZEN_FAKE_RESPONSE.to_ascii_lowercase();
    let mut hits = 0usize;
    let mut total = 0usize;
    for needle in FROZEN_TEXT_TURN_MUST_CONTAIN {
        total += 1;
        if lower.contains(&needle.to_ascii_lowercase()) {
            hits += 1;
        }
    }
    total += 1;
    let simulated_transcript_len = 2usize;
    if simulated_transcript_len >= FROZEN_TEXT_TURN_MIN_MESSAGES {
        hits += 1;
    }
    if total == 0 {
        return 1.0;
    }
    hits as f32 / total as f32
}

#[async_trait::async_trait]
impl RefineScorer for FrozenTextTurnScorer {
    async fn score(&self, harness: &HarnessState, edit: Option<&ProposedEdit>) -> f32 {
        // The fake responder ignores both the scenario prompt and the
        // candidate system prompt — exactly the documented weakness.
        frozen_text_turn_score(
            FROZEN_TEXT_TURN_PROMPT,
            &candidate_system_prompt(harness, edit),
        )
    }
}

/// Whether an env value disables the gate (`"0"`, trimmed).
fn gate_disabled_by_env_value(value: Option<&str>) -> bool {
    matches!(value, Some(v) if v.trim() == "0")
}

fn sanitize_score(score: f32) -> f32 {
    if score.is_finite() {
        score.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// System prompt for the reflector (plan-phase) agent.
pub const REFLECTOR_SYSTEM: &str = "You are a harness reflector. A user may ask to refine one part of your own operating harness (prompt notes, memory, skills, or subagent goals). The user message includes a snapshot of the current harness — base your proposal on it. Propose the SMALLEST relevant edit only — never rewrite everything, never propose changing the base system prompt (it is immutable). Reply with exactly one block:\nREFINE-EDIT:\nkind: <prompt_notes|memory|skills|subagents>\nkey: <entry key>\nvalue: <full replacement text; may span multiple lines until the rationale: line>\nrationale: <one line>\nEND-REFINE-EDIT\nIf no edit is warranted, reply with exactly: NO-EDIT";

/// Human-readable snapshot of the current harness state for the
/// plan prompt: base prompt line, prompt notes, memory entries,
/// skills (name + status + description from the unified store) and
/// subagent specs, each value clipped. Deterministic ordering
/// (sorted keys) so plans are reproducible for a given state.
#[must_use]
pub fn harness_snapshot(harness: &HarnessState) -> String {
    let mut out = String::from("[harness snapshot]\n");
    let base = harness.base_prompt().unwrap_or_default();
    out.push_str(&format!(
        "base_prompt (immutable): {}\n",
        clip_chars(base.trim(), 200)
    ));

    out.push_str("prompt_notes:\n");
    match harness.list_prompt_notes() {
        Ok(notes) if !notes.is_empty() => {
            for slug in &notes {
                let text = harness
                    .read_prompt_note(slug)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                out.push_str(&format!("- {slug}: {}\n", clip_chars(text.trim(), 300)));
            }
        }
        _ => out.push_str("- (none)\n"),
    }

    out.push_str("memory:\n");
    match harness.list_memory() {
        Ok(map) if !map.is_empty() => {
            for (k, v) in map.iter().take(30) {
                out.push_str(&format!("- {k}: {}\n", clip_chars(v.trim(), 300)));
            }
        }
        _ => out.push_str("- (none)\n"),
    }

    out.push_str("skills (unified store):\n");
    let names = harness.list_skills().unwrap_or_default();
    if names.is_empty() {
        out.push_str("- (none)\n");
    } else {
        for name in &names {
            let line = harness
                .read_skill(name)
                .ok()
                .flatten()
                .and_then(|t| primecortex_skills::parse_skill_md(&t).ok())
                .map(|d| {
                    format!(
                        "{}: {}",
                        status_label(d.status),
                        clip_chars(d.description.trim(), 200)
                    )
                })
                .unwrap_or_else(|| "unparseable".to_owned());
            out.push_str(&format!("- {name}: {line}\n"));
        }
    }

    out.push_str("subagents:\n");
    match harness.list_subagents() {
        Ok(map) if !map.is_empty() => {
            for (label, spec) in map.iter().take(20) {
                out.push_str(&format!(
                    "- {label}: {}\n",
                    clip_chars(spec.goal.trim(), 300)
                ));
            }
        }
        _ => out.push_str("- (none)\n"),
    }
    out
}

fn status_label(status: primecortex_types::SkillStatus) -> &'static str {
    match status {
        primecortex_types::SkillStatus::Candidate => "candidate",
        primecortex_types::SkillStatus::Active => "active",
        primecortex_types::SkillStatus::Archived => "archived",
    }
}

/// Holds at most one pending proposal between plan and apply.
pub struct Refiner {
    pending: Option<ProposedEdit>,
    /// Text the plan phase produced (for audit/display).
    last_plan_text: String,
    /// Held-out gate master switch (env `PRIMECORTEX_REFINE_GATE=0`
    /// overrides to off at apply time, see [`Refiner::gate_enabled`]).
    gate_enabled: bool,
    /// Gate tolerance (`candidate >= baseline - epsilon`).
    gate_epsilon: f32,
    /// Gate scorer (default: [`FrozenTextTurnScorer`], weak — see
    /// module docs; swap via [`Refiner::with_gate_scorer`]).
    scorer: Arc<dyn RefineScorer>,
}

impl Default for Refiner {
    fn default() -> Self {
        Self {
            pending: None,
            last_plan_text: String::new(),
            gate_enabled: true,
            gate_epsilon: REFINE_GATE_EPSILON,
            scorer: Arc::new(FrozenTextTurnScorer),
        }
    }
}

impl Refiner {
    /// A fresh refiner with nothing pending (held-out gate on,
    /// default [`FrozenTextTurnScorer`], epsilon
    /// [`REFINE_GATE_EPSILON`]).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Swap the held-out gate scorer (e.g. a real eval rig).
    #[must_use]
    pub fn with_gate_scorer(mut self, scorer: Arc<dyn RefineScorer>) -> Self {
        self.scorer = scorer;
        self
    }

    /// Enable/disable the held-out gate for this refiner (the env
    /// opt-out [`REFINE_GATE_ENV_VAR`] still applies on top).
    pub fn set_gate_enabled(&mut self, enabled: bool) {
        self.gate_enabled = enabled;
    }

    /// Set the gate tolerance (finite, clamped to `0.0..=1.0`;
    /// non-finite/negative input becomes `0.0` — strict).
    pub fn set_gate_epsilon(&mut self, epsilon: f32) {
        self.gate_epsilon = if epsilon.is_finite() && epsilon > 0.0 {
            epsilon.min(1.0)
        } else {
            0.0
        };
    }

    /// Effective gate state: master switch AND env not disabling
    /// (`PRIMECORTEX_REFINE_GATE=0`).
    #[must_use]
    pub fn gate_enabled(&self) -> bool {
        self.gate_enabled
            && !gate_disabled_by_env_value(std::env::var(REFINE_GATE_ENV_VAR).ok().as_deref())
    }

    /// The pending proposal, if any.
    #[must_use]
    pub fn pending(&self) -> Option<&ProposedEdit> {
        self.pending.as_ref()
    }

    /// Run the **plan phase**: one reflector turn (no mutation).
    ///
    /// The prompt contains a snapshot of the current harness
    /// ([`harness_snapshot`]) so the planner sees the state it is
    /// editing instead of proposing blind. `focus` optionally
    /// narrows the reflection (CLI `--focus`). The parsed proposal
    /// (if any) becomes pending for
    /// [`apply_pending`](Self::apply_pending) — planning alone never
    /// applies anything; the caller decides explicitly.
    pub async fn plan(
        &mut self,
        agent: &Agent,
        harness: &HarnessState,
        history: &mut Vec<Message>,
        ctx: &ToolContext,
        focus: Option<&str>,
    ) -> Result<RefineOutcome> {
        let snapshot = harness_snapshot(harness);
        let focus_line = match focus.filter(|f| !f.trim().is_empty()) {
            Some(f) => format!("\nFocus: {f}"),
            None => String::new(),
        };
        let prompt = format!(
            "Reflect on the harness and propose the smallest relevant edit.{focus_line}\n\n\
             Current harness snapshot:\n{snapshot}"
        );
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
            gate: None,
        })
    }

    /// Run the **apply phase** at a turn boundary: apply the pending
    /// edit exactly as proposed (audited, trigger `"refine:apply"`),
    /// after the held-out gate. No pending proposal ⇒ honest no-op
    /// (`applied: false`).
    ///
    /// **Gate:** baseline (`score(None)`) and candidate
    /// (`score(Some(edit))`) are computed in this same run against
    /// the in-memory overlay — the real harness is checked on the
    /// clone/overlay first and written only on pass. The edit is
    /// applied only when `candidate >= baseline - epsilon`.
    /// On a reject the outcome is `applied: false` with detail
    /// naming [`REFINE_GATE_REJECT_REASON`] and the verdict in
    /// [`RefineOutcome::gate`]; the rejection is recorded as an
    /// audit-only entry (`refine:gate-reject`) and the edit is
    /// **never** written to the harness — no transient apply, no
    /// rollback window. Opt-outs: [`Self::set_gate_enabled`],
    /// CLI `--no-gate`, `PRIMECORTEX_REFINE_GATE=0`.
    pub async fn apply_pending(&mut self, harness: &HarnessState) -> Result<RefineOutcome> {
        let Some(edit) = self.pending.take() else {
            return Ok(RefineOutcome {
                phase: RefinePhase::Apply,
                edit: None,
                applied: false,
                audit_id: None,
                detail: "no pending proposal (run the plan phase first)".to_owned(),
                gate: None,
            });
        };
        let mut gate: Option<RefineGateVerdict> = None;
        if self.gate_enabled() {
            let baseline = sanitize_score(self.scorer.score(harness, None).await);
            let candidate = sanitize_score(self.scorer.score(harness, Some(&edit)).await);
            let accepted = candidate + self.gate_epsilon >= baseline;
            let verdict = RefineGateVerdict {
                baseline,
                candidate,
                epsilon: self.gate_epsilon,
                accepted,
            };
            if !accepted {
                // Audit-only reject: the edit was scored on the
                // in-memory overlay and is never written — no
                // transient mutation, no rollback window.
                let entry = harness.append_audit_only(
                    edit.kind,
                    &edit.key,
                    "refine:gate-reject",
                    &format!(
                        "rejected by held-out gate ({REFINE_GATE_REJECT_REASON}): \
                         candidate {candidate:.2} < baseline {baseline:.2} - epsilon {:.2}",
                        self.gate_epsilon
                    ),
                )?;
                return Ok(RefineOutcome {
                    phase: RefinePhase::Apply,
                    edit: Some(edit),
                    applied: false,
                    audit_id: Some(entry.id.clone()),
                    detail: format!(
                        "rejected by held-out gate ({REFINE_GATE_REJECT_REASON}): \
                         candidate {candidate:.2} < baseline {baseline:.2} - epsilon {:.2}; \
                         edit not applied (rejection audited as {} — harness state unchanged)",
                        self.gate_epsilon, entry.id
                    ),
                    gate: Some(verdict),
                });
            }
            gate = Some(verdict);
        }
        let entry = apply_edit(harness, &edit, "refine:apply")?;
        let detail = match &gate {
            Some(v) => format!(
                "applied and audited as {}; held-out gate passed (baseline {:.2}, candidate {:.2}, epsilon {:.2})",
                entry.id, v.baseline, v.candidate, v.epsilon
            ),
            None => format!("applied and audited as {}", entry.id),
        };
        Ok(RefineOutcome {
            phase: RefinePhase::Apply,
            edit: Some(edit),
            applied: true,
            audit_id: Some(entry.id.clone()),
            detail,
            gate,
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
/// missing block, unknown kind, `base_prompt` kind, empty key/value
/// or a duplicated field yields `None` (honest "no edit proposed",
/// never a guess). The `value:` field may span multiple lines
/// (everything until the `rationale:` line) so full SKILL.md
/// replacements survive parsing intact.
pub fn parse_proposed_edit(text: &str) -> Option<ProposedEdit> {
    let start = text.find("REFINE-EDIT:")?;
    // SAFETY-UTF8: `start + marker.len()` crosses the ASCII marker
    // matched by `find` on the same string.
    #[allow(clippy::string_slice)]
    let rest = &text[start + "REFINE-EDIT:".len()..];
    let end = rest.find("END-REFINE-EDIT")?;
    // SAFETY-UTF8: `end` is the byte index of the ASCII end marker in
    // `rest` per `find` on the same string.
    #[allow(clippy::string_slice)]
    let block = &rest[..end];
    let mut kind: Option<ComponentKind> = None;
    let mut key = String::new();
    let mut value_lines: Vec<String> = Vec::new();
    let mut rationale = String::new();
    let mut seen_kind = false;
    let mut seen_key = false;
    let mut seen_value = false;
    let mut seen_rationale = false;
    let mut in_value = false;
    for line in block.lines() {
        let field = line
            .split_once(':')
            .map(|(k, _)| k.trim().to_ascii_lowercase());
        match field.as_deref() {
            Some("kind") if !in_value || !seen_value => {
                if seen_kind {
                    return None;
                }
                seen_kind = true;
                let v = line.split_once(':').map(|(_, v)| v).unwrap_or("");
                kind = ComponentKind::parse(v.trim());
                in_value = false;
            }
            Some("key") if !in_value || !seen_value => {
                if seen_key {
                    return None;
                }
                seen_key = true;
                let v = line.split_once(':').map(|(_, v)| v).unwrap_or("");
                key = v.trim().to_owned();
                in_value = false;
            }
            Some("value") if !seen_value => {
                seen_value = true;
                in_value = true;
                let v = line.split_once(':').map(|(_, v)| v).unwrap_or("");
                value_lines.push(v.trim().to_owned());
            }
            Some("rationale") => {
                if seen_rationale {
                    return None;
                }
                seen_rationale = true;
                in_value = false;
                let v = line.split_once(':').map(|(_, v)| v).unwrap_or("");
                rationale = v.trim().to_owned();
            }
            _ => {
                if in_value {
                    value_lines.push(line.to_owned());
                }
            }
        }
    }
    let kind = kind?;
    let value = value_lines.join("\n").trim().to_owned();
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
    // Code Mode gate (A3): the reflector turn runs over the full
    // registry (codemode included) on the refine surface.
    .with_codemode_gate("reflector")
}

/// Convenience: plan + parse in two calls (used by the CLI and tests).
/// Returns the outcome; the proposal stays pending on `refiner`.
pub async fn plan_refine_edit(
    refiner: &mut Refiner,
    agent: &Agent,
    harness: &HarnessState,
    history: &mut Vec<Message>,
    ctx: &ToolContext,
    focus: Option<&str>,
) -> Result<RefineOutcome> {
    refiner.plan(agent, harness, history, ctx, focus).await
}

/// Append current prompt notes to a system prompt (the way ρ edits
/// reach a model prompt honestly: as visible context, labelled as
/// notes). Returns `system` unchanged when there are no notes.
///
/// **Wiring status (honest):** the default agent turn does not call
/// this yet — harness prompt notes currently take effect through
/// the refine plan snapshot, the gate candidate prompt
/// ([`gate_candidate_system_prompt`]) and `harness show`. Turn-path
/// wiring (as a dynamic user suffix, not a system prefix) is owned
/// by the parallel loop task (pc10-loop); this helper is kept as
/// the rendering seam for that wiring, not a silent no-op.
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
            .plan(&agent, &harness, &mut history, &ctx(), Some("be briefer"))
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
        let applied = refiner.apply_pending(&harness).await.expect("apply");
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
        let again = refiner.apply_pending(&harness).await.expect("apply again");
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
            .plan(&agent, &harness, &mut history, &ctx(), None)
            .await
            .expect("plan");
        assert!(plan.edit.is_none());
        let applied = refiner.apply_pending(&harness).await.expect("apply");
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

    /// Mock scorer seam: fixed baseline/candidate scores. This is
    /// how the reject path is proven — the shipped fake scorer
    /// cannot lower a score (see module docs on gate strength).
    struct MapScorer {
        baseline: f32,
        candidate: f32,
    }

    #[async_trait::async_trait]
    impl RefineScorer for MapScorer {
        async fn score(&self, _harness: &HarnessState, edit: Option<&ProposedEdit>) -> f32 {
            match edit {
                None => self.baseline,
                Some(_) => self.candidate,
            }
        }
    }

    async fn planned_refiner(
        tag: &str,
        scorer: Arc<dyn RefineScorer>,
    ) -> (std::path::PathBuf, HarnessState, Refiner) {
        let (dir, harness) = tmp_harness(tag);
        let agent = reflector_with(GOOD_PLAN);
        let mut refiner = Refiner::new().with_gate_scorer(scorer);
        let mut history = Vec::new();
        refiner
            .plan(&agent, &harness, &mut history, &ctx(), None)
            .await
            .expect("plan");
        (dir, harness, refiner)
    }

    #[tokio::test]
    async fn gate_rejects_score_lowering_edit_and_audits_reject() {
        let (dir, harness, mut refiner) = planned_refiner(
            "gate-reject",
            Arc::new(MapScorer {
                baseline: 1.0,
                candidate: 0.5,
            }),
        )
        .await;
        let out = refiner.apply_pending(&harness).await.expect("apply");
        assert!(!out.applied, "regressing edit must not be applied");
        assert!(
            out.detail.contains(REFINE_GATE_REJECT_REASON),
            "detail must name the reject reason: {}",
            out.detail
        );
        assert!(out.edit.is_some(), "rejected edit stays visible");
        let verdict = out.gate.expect("gate verdict present");
        assert!(!verdict.accepted);
        assert_eq!(verdict.baseline, 1.0);
        assert_eq!(verdict.candidate, 0.5);
        // Net harness state unchanged — and never transiently mutated:
        // exactly ONE audit-only reject entry, no apply entry at all.
        assert_eq!(harness.read_memory("style").expect("read"), None);
        let log = harness.audit_log().expect("audit");
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0].trigger, "refine:gate-reject");
        assert_eq!(log[0].op, crate::harness::CrudOp::Reject);
        assert_eq!(log[0].id, out.audit_id.expect("reject audit id"));
        assert_eq!(log[0].before, None, "entry did not exist before or after");
        assert_eq!(log[0].after, None, "rejected edit never landed");
        // Proposal consumed despite the reject.
        assert!(refiner.pending().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gate_accepts_neutral_edit_within_epsilon() {
        let (dir, harness, mut refiner) = planned_refiner(
            "gate-epsilon",
            Arc::new(MapScorer {
                baseline: 1.0,
                candidate: 0.97,
            }),
        )
        .await;
        let out = refiner.apply_pending(&harness).await.expect("apply");
        assert!(out.applied, "0.97 >= 1.0 - 0.05 must pass: {}", out.detail);
        let verdict = out.gate.expect("verdict");
        assert!(verdict.accepted);
        assert_eq!(
            harness.read_memory("style").expect("read"),
            Some("prefer short answers".to_owned())
        );
        // Accept path writes exactly one audit entry (no reject noise).
        let log = harness.audit_log().expect("audit");
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].trigger, "refine:apply");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn gate_opt_out_applies_even_regressing_edit() {
        let (dir, harness, mut refiner) = planned_refiner(
            "gate-optout",
            Arc::new(MapScorer {
                baseline: 1.0,
                candidate: 0.0,
            }),
        )
        .await;
        refiner.set_gate_enabled(false);
        assert!(!refiner.gate_enabled());
        let out = refiner.apply_pending(&harness).await.expect("apply");
        assert!(out.applied, "opt-out must skip the gate: {}", out.detail);
        assert!(out.gate.is_none());
        assert_eq!(
            harness.read_memory("style").expect("read"),
            Some("prefer short answers".to_owned())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn gate_env_opt_out_value_parsing() {
        assert!(gate_disabled_by_env_value(Some("0")));
        assert!(gate_disabled_by_env_value(Some(" 0 ")));
        assert!(!gate_disabled_by_env_value(Some("1")));
        assert!(!gate_disabled_by_env_value(Some("")));
        assert!(!gate_disabled_by_env_value(None));
    }

    #[tokio::test]
    async fn frozen_fake_scorer_is_deterministic_and_prompt_insensitive() {
        // Honest weakness pinned down: the fake responder ignores the
        // prompt, so baseline == candidate == 1.0 for any edit — the
        // default gate accepts neutral edits and cannot see semantic
        // harm. (Blank-prompt structural check is exercised via the
        // empty string directly.)
        assert_eq!(frozen_text_turn_score("anything", "base prompt"), 1.0);
        assert_eq!(frozen_text_turn_score("anything", "   "), 0.0);
        let (dir, harness) = tmp_harness("frozen-scorer");
        let scorer = FrozenTextTurnScorer;
        let edit = ProposedEdit {
            kind: ComponentKind::PromptNotes,
            key: "style".to_owned(),
            value: "never say the word ready again".to_owned(),
            rationale: "adversarial".to_owned(),
        };
        assert_eq!(scorer.score(&harness, None).await, 1.0);
        assert_eq!(scorer.score(&harness, Some(&edit)).await, 1.0);
        let _ = std::fs::remove_dir_all(&dir);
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

    #[test]
    fn snapshot_contains_current_harness_state() {
        // The plan prompt must show the planner the real state.
        let (dir, harness) = tmp_harness("snapshot");
        harness
            .create_memory("style", "prefer short answers", "cli")
            .expect("mem");
        harness
            .create_prompt_note("tone", "be terse", "cli")
            .expect("note");
        let snap = harness_snapshot(&harness);
        assert!(snap.contains("[harness snapshot]"), "{snap}");
        assert!(snap.contains("prefer short answers"), "{snap}");
        assert!(snap.contains("be terse"), "{snap}");
        // Gate candidate prompt overlays a memory edit in memory only.
        let edit = ProposedEdit {
            kind: ComponentKind::Memory,
            key: "style".to_owned(),
            value: "prefer long essays".to_owned(),
            rationale: String::new(),
        };
        let candidate = gate_candidate_system_prompt(&harness, Some(&edit));
        assert!(candidate.contains("prefer long essays"), "{candidate}");
        assert_eq!(
            harness.read_memory("style").expect("read").as_deref(),
            Some("prefer short answers"),
            "overlay must not mutate the real harness"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parser_accepts_multiline_skill_values_and_rejects_duplicates() {
        let plan = "REFINE-EDIT:\nkind: skills\nkey: my-skill\nvalue: ---\nname: my-skill\nstatus: candidate\n---\nBody line.\nrationale: needed\nEND-REFINE-EDIT";
        let edit = parse_proposed_edit(plan).expect("multiline skill value parses");
        assert!(
            edit.value.starts_with("---\nname: my-skill"),
            "{:?}",
            edit.value
        );
        assert!(edit.value.contains("Body line."), "{:?}", edit.value);
        // Duplicated fields are rejected deterministically.
        let dup = "REFINE-EDIT:\nkind: memory\nkind: skills\nkey: k\nvalue: v\nEND-REFINE-EDIT";
        assert!(parse_proposed_edit(dup).is_none());
    }
}
