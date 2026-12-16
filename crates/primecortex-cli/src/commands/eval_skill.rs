//! `primecortex eval bench --skill NAME` — the skill A/B producer
//! (G2). Runs arm A (no skills) and arm B (only this skill) over
//! the bench tasks the skill applies to and records one bound
//! eval run (`record_skill_eval_run`) that `skills promote --run`
//! consumes. The record kind comes from the provider slug inside
//! the producer (fake/echo → `contract`, else `live`) — never from
//! a flag; `--fake` therefore always yields a contract record.

use super::*;

/// `primecortex eval bench --skill <name> [--held-out] [--fake]`.
///
/// Prints n, both arm means and the honest statistics note. When
/// the skill applies to no bench task, records nothing and says
/// so (exit 0: the selection probe is a report, not a failure).
pub(crate) async fn cmd_eval_bench_skill(
    flags: Flags,
    profile: primecortex_eval::HarnessProfile,
    include_held_out: bool,
    skill_name: String,
) -> anyhow::Result<()> {
    if let Err(e) = primecortex_skills::validate_skill_name(&skill_name) {
        eprintln!("{e}");
        std::process::exit(2);
    }
    let dir = data_dir(&flags);
    let skill_registry = load_skills(&dir)?;
    if skill_registry.get(&skill_name).is_none() {
        eprintln!(
            "skill {skill_name:?} not found under {} (run `primecortex skills list`)",
            skills_dir(&dir).display()
        );
        std::process::exit(1);
    }
    let Some(skill_file) = skill_registry.file_path(&skill_name) else {
        eprintln!(
            "skill {skill_name:?} has no backing SKILL.md file to hash; \
             the bench binds evidence to exact file bytes"
        );
        std::process::exit(1);
    };
    let bytes = std::fs::read(&skill_file)
        .map_err(|e| anyhow::anyhow!("read {}: {e}", skill_file.display()))?;
    let sha = primecortex_eval::skill_sha256(&bytes);
    let provider: Arc<dyn Provider> = if flags.common.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let selection_cwd = cwd(&flags);
    let scenarios = primecortex_eval::ArtifactScenario::builtin_v2();
    let report = primecortex_eval::run_skill_bench(primecortex_eval::SkillBenchInput {
        provider,
        tools: registry(),
        base_cfg: flags_agent_config(&flags),
        selection_cwd: Some(selection_cwd),
        registry: &skill_registry,
        skill_name: &skill_name,
        skill_sha256: &sha,
        scenarios: &scenarios,
        include_held_out,
        profile,
    })
    .await;
    let Some(report) = report else {
        println!(
            "skill {skill_name:?} applies to no bench task (registry selection over task prompts); nothing recorded"
        );
        return Ok(());
    };
    for task_id in &report.task_ids {
        println!(
            "{task_id} [{}]: arm_a={:.3} arm_b={:.3}",
            report.provider_mode,
            report.scores_a.get(task_id).copied().unwrap_or(0.0),
            report.scores_b.get(task_id).copied().unwrap_or(0.0)
        );
    }
    println!(
        "skill bench {skill_name} [{}]: n={} A={:.3} B={:.3}",
        report.provider_mode,
        report.task_count(),
        report.arm_a_mean,
        report.arm_b_mean
    );
    println!(
        "no significance test yet (statistics are T16): n={} A={:.3} B={:.3}",
        report.task_count(),
        report.arm_a_mean,
        report.arm_b_mean
    );
    let ts = chrono::Utc::now().timestamp();
    let run_id = format!("skill-bench-{skill_name}-{ts}-{}", std::process::id());
    match primecortex_eval::record_skill_eval_run(
        &dir,
        &run_id,
        ts,
        &report.provider_mode,
        report.scores_b.clone(),
        report.binding(),
    ) {
        Ok(_) => eprintln!("recorded eval run: {run_id}"),
        Err(e) => {
            eprintln!("error: could not record skill bench run: {e}");
            std::process::exit(1);
        }
    }
    // Same gate `skills promote` applies, previewed so the user
    // sees the verdict (and its named reason) right away.
    match primecortex_eval::load_eval_run(&dir, &run_id)
        .map(|rec| primecortex_eval::check_skill_promotion(&rec, &skill_name, &sha))
    {
        Ok(Ok(_score)) => {
            println!("promote with: primecortex skills promote {skill_name} --run {run_id}")
        }
        Ok(Err(reason)) => println!("not promotable yet: {reason}"),
        Err(e) => eprintln!("warning: recorded run {run_id} failed to reload: {e}"),
    }
    Ok(())
}
