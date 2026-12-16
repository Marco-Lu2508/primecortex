//! The Think-Act-Observe agent loop.
//!
//! One turn = stream the model, collect text + tool calls, execute tools
//! (approval-gated), feed results back, repeat until the model stops or the
//! step budget runs out. Compaction and memory injection hook in here.

pub mod agent;
pub mod agent_tools;
pub mod checkpoint;
pub mod compaction;
pub mod config_hooks;
pub mod context;
pub mod guardrails;
pub mod harness;
pub mod hooks;
mod memory_lesson;
pub mod memory_quarantine;
pub mod paging;
pub mod profile;
pub mod redact;
pub mod refine;
pub mod reflect;
pub mod rules;
pub mod session_store;
pub mod sink;
pub mod subagent;
pub mod trust;

pub use agent::critic::{
    ChangedFile, DEFAULT_REVIEW_DIFF_TOKEN_BUDGET, ExecutedCommand, MAX_REVIEW_ISSUES,
    MAX_REVIEW_ROUNDS, ReviewDecision, ReviewIssue, ReviewMode, ReviewTrace, TurnChangeFacts,
    build_critic_request, parse_critic_verdict, render_revision_note, review_decision, trace_event,
};
pub use agent::{
    Agent, AgentBudget, AgentCallGate, AgentConfig, Approver, AsyncApprover, DEFAULT_HOLDOUT_PCT,
    DEFAULT_HOLDOUT_SALT, DEFAULT_MAX_OUTPUT_TOKENS, DEFAULT_MAX_SESSION_TOKENS,
    DEFAULT_MAX_TURN_TOKENS, LEARNED_CONTEXT_CHARS_PER_TOKEN_ESTIMATE, MAX_DYNAMIC_CONTEXT_CHARS,
    MAX_LEARNED_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE, MAX_SELF_REFINE_ROUNDS,
    ReviewFacts, RunawayTelemetry, SessionVerdict, SessionVerdictReport, SharedAsyncApprover,
    SharedTurnObserver, TurnObserver, TurnOutcome, apply_holdout_assignment, assign_holdout_arm,
    build_lesson_signature_map, estimate_learned_context_tokens, lesson_mistake_signature,
    parse_holdout_pct, record_session_verdict, select_lessons_by_utility, self_refine_continues,
    token_overlap,
};
pub use agent_tools::{
    ClarifyTool, CoreToolDeps, MemoryAddTool, MemoryForgetTool, MemoryRecallTool,
    SessionSearchTool, SkillListTool, SkillManageTool, SkillViewTool, register_core_agent_tools,
};
pub use checkpoint::{
    CHECKPOINT_ROOT, CheckpointEntry, CheckpointManifest, CheckpointStore, MANIFEST_NAME,
    affected_paths, ensure_primecortex_excluded,
};
pub use compaction::{
    BOOKMARK_MARKER, CompactionConfig, CompactionMode, CompactionOutcome, Compactor,
    MAX_BOOKMARK_CHARS, MAX_BOOKMARKS, compact, estimate_message_tokens, estimate_tokens,
    extract_bookmarks,
};
pub use config_hooks::{CompositeHooks, ConfigHooks, HookSpec, HooksConfig};
pub use context::{
    CONTEXT_FILE_NAMES, CachedSessionContext, ContextFile, PERSONALITY_DEFAULT,
    PERSONALITY_FILE_ENV, SessionContext, UrlFetcher, collect_context_files, count_at_references,
    effective_system_prompt, expand_at_references, personality_file_path, resolve_personality,
};
pub use guardrails::{GuardrailDecision, Guardrails};
pub use harness::{
    AuditEntry, ComponentKind, CrudOp, DEFAULT_BASE_PROMPT, HarnessState, SubagentSpec,
};
pub use hooks::{HookNotifier, HookPipeline, HookVerdict, NoopHooks};
pub use paging::{
    DEFAULT_PAGE_SIZE, Page, PageStatus, PagedHistory, page_token_table, page_tool_definitions,
    run_page_tool,
};
pub use profile::{
    DEFAULT_PROFILE_NUDGE_INTERVAL, ENTITY_TAG_PREFIX, MAX_DEDUP_CONTEXT, MAX_ENTITIES_PER_FACT,
    MAX_EXISTING_PROFILE_FACTS, MAX_LINKS_PER_FACT, MAX_PROFILE_FACT_CHARS,
    MAX_PROFILE_FACTS_PER_TURN, MAX_PROFILE_PROMPT_CHARS, PROFILE_TAG, ProfileExtractor,
    ProfileFact, SUPERSEDED_CONFIDENCE_FACTOR, SUPERSEDED_TAG, extract_entities,
    parse_profile_facts, persist_profile_facts, related_profile_context,
    render_profile_preferences, transcript_tail,
};
pub use redact::{REDACTED, RedactingHook, redact_str, redact_value};
pub use refine::{
    FrozenTextTurnScorer, ProposedEdit, REFINE_GATE_ENV_VAR, REFINE_GATE_EPSILON,
    REFINE_GATE_REJECT_REASON, RefineGateVerdict, RefineOutcome, RefinePhase, RefineScorer,
    Refiner, plan_refine_edit, prompt_with_harness_notes, reflector_agent,
};
pub use reflect::{
    MAX_REFLECTION_CHARS, MAX_REFLECTIONS_IN_PROMPT, REFLECTION_IMPORTANCE_THRESHOLD, Reflection,
    ReflectionTrigger, Reflector, importance_sum_recent, recent_reflections_for_prompt,
    reflection_due, render_reflections, turn_outcome_label,
};
pub use rules::{PolicyRule, PolicyRuleSet, RuleAction, RuleSource, SourcedRule};
pub use session_store::{
    HoldoutArm, HoldoutArmMetrics, HoldoutReport, HoldoutSessionInput,
    INJECTION_PROVENANCE_HEURISTIC, INJECTION_PROVENANCE_MODEL, INJECTION_PROVENANCE_STORE,
    INJECTION_PROVENANCE_STORE_SHADOW, MediaPolicy, MistakeSignature, SessionHit, SessionStore,
    TurnInjection, holdout_report, strip_media_for_storage,
};
pub use sink::{SessionSink, StoreSink};
pub use subagent::{
    CancelSource, DEFAULT_SUBAGENT_MAX_DEPTH, HARD_SUBAGENT_MAX_DEPTH, MAX_SUBAGENT_TASKS_PER_CALL,
    READ_ONLY_SUBAGENT_TOOLS, SubagentApprovers, SubagentBudget, SubagentDelegateTool,
    SubagentManageTool, SubagentManager, SubagentSnapshot, SubagentStatus, attach_subagent_tools,
    attach_subagent_tools_ex, with_subagent_tool,
};
pub use trust::{
    TRUST_STORE_FILE_NAME, canonical_workspace_key, is_trusted_workspace, list_trusted_workspaces,
    trust_store_path, trust_workspace, untrust_workspace,
};

/// Panic-proof smoke cover for audited text scanners in core:
/// multi-byte input at every offset must never split a char.
#[cfg(test)]
mod utf8_smoke_tests {
    use crate::compaction::compact;
    use crate::refine::parse_proposed_edit;
    use primecortex_types::Message;

    #[test]
    fn audited_scanners_survive_multibyte_text() {
        let _ = parse_proposed_edit(
            "x REFINE-EDIT: ä♣😀 END-REFINE-EDIT",
        );
        let hist: Vec<Message> = (0..12)
            .map(|i| Message::user(format!("ä♣😀 turn {i}")))
            .collect();
        let _ = compact(hist, 4);
        for pad in 0..6 {
            let text = format!("hand {}{}", "x".repeat(pad), "♣♦♥♠".repeat(80));
            let out = crate::session_store::search::highlight_snippet(
                &text,
                &["hand".to_owned()],
            );
            assert!(out.starts_with("[hand]"), "{out}");
        }
    }
}
