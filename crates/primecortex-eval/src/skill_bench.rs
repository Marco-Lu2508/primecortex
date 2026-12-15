//! Skill bench: the A/B producer behind `eval bench --skill` (G2).
//!
//! For one named skill it selects the bench tasks the skill applies
//! to (the registry's own keyword selection over each task prompt,
//! evaluated with the skill presented as active so candidates can
//! be measured before promotion), then runs the same tasks twice
//! with the same provider: arm A with no skills injected, arm B
//! with only this skill in the registry. Rig fake scripts are
//! stripped for both arms — the provider under test drives every
//! turn, so the evidence measures the provider+skill, never a
//! script. The record kind comes from the provider slug (`fake` /
//! `echo` → `contract`, anything else → `live`), never from the
//! scenario list or a flag.

use primecortex_core::AgentConfig;
use primecortex_provider::Provider;
use primecortex_skills::SkillRegistry;
use primecortex_tools::ToolRegistry;
use primecortex_types::SkillStatus;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::HarnessProfile;
use crate::bench::{ArtifactBenchOpts, run_artifact_scenarios};
use crate::recorded::SkillBinding;
use crate::scenario::{ArtifactScenario, Split};

/// Provider-mode label for a provider slug: fake/echo wires measure
/// harness mechanics only (`contract`); every other provider is a
/// live measurement (`live`). Single source of truth for the skill
/// bench record kind.
#[must_use]
pub fn provider_mode_for_slug(slug: &str) -> &'static str {
    match slug {
        "fake" | "echo" | "fake-scripted" => "contract",
        _ => "live",
    }
}

/// One completed skill-bench A/B (both arms over the same tasks).
#[derive(Debug, Clone, PartialEq)]
pub struct SkillBenchReport {
    /// Evaluated skill name.
    pub skill_name: String,
    /// SHA-256 hex of the evaluated `SKILL.md` bytes (caller-bound).
    pub skill_sha256: String,
    /// `contract` / `live`, derived from the provider slug.
    pub provider_mode: String,
    /// Selected task ids, in run order.
    pub task_ids: Vec<String>,
    /// Arm A (no skills) per-task check scores.
    pub scores_a: BTreeMap<String, f32>,
    /// Arm B (only this skill) per-task check scores.
    pub scores_b: BTreeMap<String, f32>,
    /// Arm A mean over `task_ids`.
    pub arm_a_mean: f32,
    /// Arm B mean over `task_ids` (the promotion score candidate).
    pub arm_b_mean: f32,
}

impl SkillBenchReport {
    /// Number of tasks in the A/B.
    #[must_use]
    pub fn task_count(&self) -> usize {
        self.task_ids.len()
    }

    /// The [`SkillBinding`] this report records (hash-covered by
    /// [`crate::record_eval_run`]-style recording via
    /// `record_skill_eval_run`).
    #[must_use]
    pub fn binding(&self) -> SkillBinding {
        SkillBinding {
            skill_name: self.skill_name.clone(),
            skill_sha256: self.skill_sha256.clone(),
            arm_a_mean: self.arm_a_mean,
            arm_b_mean: self.arm_b_mean,
            task_count: self.task_count(),
            task_ids: self.task_ids.clone(),
        }
    }
}

/// Registry holding only `doc`, presented as active: the selection
/// and arm-B injection surface for one skill under test. Candidates
/// must be measurable before promotion earns them active status, so
/// the bench forces the presentation — the *recorded* skill stays
/// whatever its file says (the sha binds the bytes, not the flag).
fn only_skill_registry(doc: &primecortex_skills::SkillDocument) -> SkillRegistry {
    let mut presented = doc.clone();
    presented.status = SkillStatus::Active;
    let mut reg = SkillRegistry::new();
    reg.insert(presented);
    reg
}

fn mean_of(values: &[f32]) -> f32 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f32>() / values.len() as f32
    }
}

/// Inputs for [`run_skill_bench`] (one struct so the call stays
/// explicit about which provider/config/skill bytes it binds).
pub struct SkillBenchInput<'a> {
    /// Provider driving both arms (same instance, same seeds).
    pub provider: Arc<dyn Provider>,
    /// Tool registry for both arms.
    pub tools: Arc<ToolRegistry>,
    /// Base agent config (arm A clears its skill registry; arm B
    /// replaces it with only the skill under test).
    pub base_cfg: AgentConfig,
    /// Cwd scoping selection ("applies to"); `None` = unscoped.
    pub selection_cwd: Option<String>,
    /// Registry the skill is selected/loaded from.
    pub registry: &'a SkillRegistry,
    /// Name of the skill under test.
    pub skill_name: &'a str,
    /// SHA-256 of the skill's exact `SKILL.md` file bytes.
    pub skill_sha256: &'a str,
    /// Bench tasks to select over.
    pub scenarios: &'a [ArtifactScenario],
    /// Include held-out tasks in selection/runs.
    pub include_held_out: bool,
    /// Harness profile for both arms.
    pub profile: HarnessProfile,
}

/// Run the skill A/B over the selected scenarios and return the
/// report, or `None` when the skill applies to no (in-split) task
/// — the caller records nothing in that case and says so.
pub async fn run_skill_bench(input: SkillBenchInput<'_>) -> Option<SkillBenchReport> {
    let doc = input.registry.get(input.skill_name)?.clone();
    let presented = only_skill_registry(&doc);
    let mut selected: Vec<ArtifactScenario> = Vec::new();
    for scenario in input.scenarios {
        if scenario.split == Split::HeldOut && !input.include_held_out {
            continue;
        }
        let applies = presented
            .select_for_project(&scenario.prompt, input.selection_cwd.as_deref())
            .iter()
            .any(|(name, _)| name == input.skill_name);
        if applies {
            let mut stripped = scenario.clone();
            stripped.fake_script = None;
            selected.push(stripped);
        }
    }
    if selected.is_empty() {
        return None;
    }
    let opts = ArtifactBenchOpts {
        include_held_out: true,
        profile: input.profile,
    };
    let mut cfg_a = input.base_cfg.clone();
    cfg_a.skill_registry = None;
    let report_a = run_artifact_scenarios(
        Arc::clone(&input.provider),
        Arc::clone(&input.tools),
        cfg_a,
        &selected,
        &opts,
    )
    .await;
    let mut cfg_b = input.base_cfg;
    cfg_b.skill_registry = Some(Arc::new(std::sync::Mutex::new(presented)));
    let report_b = run_artifact_scenarios(
        Arc::clone(&input.provider),
        input.tools,
        cfg_b,
        &selected,
        &opts,
    )
    .await;
    let scores_a: BTreeMap<String, f32> = report_a
        .runs
        .iter()
        .map(|r| (r.name.clone(), r.check_score))
        .collect();
    let scores_b: BTreeMap<String, f32> = report_b
        .runs
        .iter()
        .map(|r| (r.name.clone(), r.check_score))
        .collect();
    let task_ids: Vec<String> = selected.iter().map(|s| s.name.clone()).collect();
    let arm = |scores: &BTreeMap<String, f32>| {
        mean_of(
            &task_ids
                .iter()
                .map(|t| scores.get(t).copied().unwrap_or(0.0))
                .collect::<Vec<_>>(),
        )
    };
    Some(SkillBenchReport {
        skill_name: input.skill_name.to_owned(),
        skill_sha256: input.skill_sha256.to_owned(),
        provider_mode: provider_mode_for_slug(input.provider.slug()).to_owned(),
        arm_a_mean: arm(&scores_a),
        arm_b_mean: arm(&scores_b),
        task_ids,
        scores_a,
        scores_b,
    })
}

#[cfg(test)]
mod tests;
