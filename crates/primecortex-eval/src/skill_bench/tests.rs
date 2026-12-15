//! Skill-bench A/B tests (G2): a scripted non-fake provider passes
//! the task only when the skill text is in its context.

use super::*;
use crate::recorded::{check_skill_promotion, load_eval_run, record_skill_eval_run, skill_sha256};
use async_trait::async_trait;
use futures::stream::{self, Stream};
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent, ToolCallRequest};
use primecortex_tools::ToolRegistry;
use primecortex_tools::builtins::WriteFileTool;
use primecortex_types::Result as PResult;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

/// Non-fake scripted provider (slug → `live`): writes the expected
/// greeting artifact only when the skill marker reached its
/// context (which happens only in arm B, where the registry holds
/// exactly this skill and the turn injects its full text).
struct MarkerProvider {
    marker: String,
    wrote: AtomicBool,
}

#[async_trait]
impl Provider for MarkerProvider {
    fn slug(&self) -> &str {
        "scripted-skillbench"
    }

    fn default_model(&self) -> &str {
        "scripted-test-model"
    }

    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> PResult<Pin<Box<dyn Stream<Item = PResult<ProviderEvent>> + Send>>> {
        let mut haystack = req.system.clone();
        for message in &req.messages {
            haystack.push_str(&message.plain_text());
        }
        let mut events = Vec::new();
        if haystack.contains(&self.marker) && !self.wrote.swap(true, Ordering::SeqCst) {
            events.push(Ok(ProviderEvent::TextDelta("writing greeting".to_owned())));
            events.push(Ok(ProviderEvent::ToolCall(ToolCallRequest {
                id: "marker-write".to_owned(),
                name: "fs.write".to_owned(),
                arguments: serde_json::json!({
                    "path": "greeting.txt",
                    "content": "hello artifact\n"
                }),
            })));
        } else {
            events.push(Ok(ProviderEvent::TextDelta("nothing to do".to_owned())));
        }
        events.push(Ok(ProviderEvent::Done {
            finish_reason: "stop".to_owned(),
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
        }));
        Ok(Box::pin(stream::iter(events)))
    }
}

fn temp_root(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-skillbench-{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    dir
}

const SKILL_TEXT: &str = "---\nname: greeting-helper\ndescription: create greeting hello artifact short\nwhen_to_use: greeting, artifact\nversion: 1\nstatus: candidate\n---\nSKILL-MARKER-777 Create greeting.txt containing a short hello artifact.\n";

#[tokio::test]
async fn skill_bench_ab_produces_bound_live_record_that_promotes() {
    let root = temp_root("ab");
    let skills_root = root.join("skills");
    let skill_dir = skills_root.join("greeting-helper");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    let skill_file = skill_dir.join("SKILL.md");
    std::fs::write(&skill_file, SKILL_TEXT).expect("write skill");
    let sha = skill_sha256(&std::fs::read(&skill_file).expect("read skill"));
    let registry = SkillRegistry::load_dir(&skills_root).expect("load skills");
    assert_eq!(
        registry.file_path("greeting-helper"),
        Some(skill_file.clone())
    );

    let mut tools = ToolRegistry::new();
    tools.register(Arc::new(WriteFileTool));
    let provider: Arc<dyn Provider> = Arc::new(MarkerProvider {
        marker: "SKILL-MARKER-777".to_owned(),
        wrote: AtomicBool::new(false),
    });
    let scenarios = ArtifactScenario::builtin_v2();
    let report = run_skill_bench(SkillBenchInput {
        provider,
        tools: Arc::new(tools),
        base_cfg: AgentConfig::default(),
        selection_cwd: Some(root.to_string_lossy().into_owned()),
        registry: &registry,
        skill_name: "greeting-helper",
        skill_sha256: &sha,
        scenarios: &scenarios,
        include_held_out: false,
        profile: HarnessProfile::Rich,
    })
    .await
    .expect("skill applies to the greeting task");
    assert_eq!(report.task_ids, vec!["write-file-content".to_owned()]);
    assert_eq!(report.provider_mode, "live", "non-fake provider → live");
    assert_eq!(report.arm_a_mean, 0.0, "arm A (no skill) fails: {report:?}");
    assert_eq!(report.arm_b_mean, 1.0, "arm B (skill) passes: {report:?}");

    // Library-level bound live record → promotion gate passes.
    let data = root.join("data");
    record_skill_eval_run(
        &data,
        "skill-run-1",
        1_700_000_000,
        &report.provider_mode,
        report.scores_b.clone(),
        report.binding(),
    )
    .expect("record bound run");
    let loaded = load_eval_run(&data, "skill-run-1").expect("load bound run");
    let score = check_skill_promotion(&loaded, "greeting-helper", &sha).expect("eligible");
    assert_eq!(score, 1.0);
    let mut candidate = primecortex_types::Skill::candidate(
        "greeting-helper",
        "create greeting hello artifact short",
        "SKILL-MARKER-777 instructions",
    );
    assert!(
        primecortex_skills::promote_if_better(&mut candidate, None, score),
        "bound live B score promotes through the lifecycle gate"
    );

    // Edit the skill afterwards → the same record is refused.
    let mut edited = std::fs::read_to_string(&skill_file).expect("read skill again");
    edited.push_str("edited after the eval run\n");
    std::fs::write(&skill_file, edited).expect("edit skill");
    let new_sha = skill_sha256(&std::fs::read(&skill_file).expect("read edited"));
    let err = check_skill_promotion(&loaded, "greeting-helper", &new_sha).expect_err("refused");
    assert!(err.contains("skill changed since the eval run"), "{err}");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn skill_bench_no_applicable_task_records_nothing() {
    let root = temp_root("none");
    let skills_root = root.join("skills");
    let skill_dir = skills_root.join("cooking-helper");
    std::fs::create_dir_all(&skill_dir).expect("mkdir skill");
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: cooking-helper\ndescription: bake sourdough bread at home\nwhen_to_use: sourdough, baking\nversion: 1\nstatus: candidate\n---\nKnead the dough.\n",
    )
    .expect("write skill");
    let registry = SkillRegistry::load_dir(&skills_root).expect("load skills");
    let sha = skill_sha256(b"cooking");
    let scenarios = ArtifactScenario::builtin_v2();
    let report = run_skill_bench(SkillBenchInput {
        provider: Arc::new(MarkerProvider {
            marker: "SKILL-MARKER-777".to_owned(),
            wrote: AtomicBool::new(false),
        }),
        tools: Arc::new(ToolRegistry::new()),
        base_cfg: AgentConfig::default(),
        selection_cwd: Some(root.to_string_lossy().into_owned()),
        registry: &registry,
        skill_name: "cooking-helper",
        skill_sha256: &sha,
        scenarios: &scenarios,
        include_held_out: false,
        profile: HarnessProfile::Rich,
    })
    .await;
    assert!(
        report.is_none(),
        "no task applies → no report, nothing recorded"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn provider_mode_comes_from_the_provider_slug() {
    assert_eq!(provider_mode_for_slug("fake"), "contract");
    assert_eq!(provider_mode_for_slug("echo"), "contract");
    assert_eq!(provider_mode_for_slug("fake-scripted"), "contract");
    assert_eq!(provider_mode_for_slug("scripted-skillbench"), "live");
    assert_eq!(provider_mode_for_slug("openrouter"), "live");
}
