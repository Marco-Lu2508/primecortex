//! Agent tests: config.

use std::sync::Mutex;

use super::super::*;

use super::common::*;

#[test]
fn config_hash_stable_and_sensitive_to_mode_store_and_knobs() {
    fn inputs() -> ConfigHashInputs {
        ConfigHashInputs {
            tool_names: vec!["fs.read".to_owned(), "fs.write".to_owned()],
            lesson_store_mode: LessonStoreMode::ReadWrite,
            holdout_pct: DEFAULT_HOLDOUT_PCT,
            holdout_salt: DEFAULT_HOLDOUT_SALT.to_owned(),
            store_snapshot_hash: "snapshot-a".to_owned(),
            max_steps: 25,
            max_repeats: 3,
            injection_budget_chars: MAX_LEARNED_CONTEXT_CHARS,
            lesson_injection_max_chars: LESSON_INJECTION_MAX_CHARS,
            stall_no_progress_steps: crate::guardrails::STALL_NO_PROGRESS_STEPS,
            stall_identical_errors: crate::guardrails::STALL_IDENTICAL_ERRORS,
            keepalive_enabled: false,
            verify_filter_enabled: false,
            costly_success_p50_override: None,
            budget_max_turn_tokens: None,
            budget_max_session_tokens: None,
            reasoning_effort: "high".to_owned(),
            max_output_tokens: None,
            review: ReviewMode::Auto,
            review_rounds: 1,
            feedback_reflection: FeedbackReflectionMode::Auto,
            episodes: EpisodesMode::Auto,
            episodes_k: 3,
            episodes_tokens: 1500,
            episodes_recent: 4,
        }
    }
    let base = compute_config_hash(&inputs());
    assert_eq!(base.len(), 64, "sha256 hex: {base}");
    assert_eq!(
        compute_config_hash(&inputs()),
        base,
        "same config -> same hash"
    );
    // Tool order / duplicates never matter (sorted+deduplicated).
    let mut shuffled = inputs();
    shuffled.tool_names = vec![
        "fs.write".to_owned(),
        "fs.read".to_owned(),
        "fs.read".to_owned(),
    ];
    assert_eq!(
        compute_config_hash(&shuffled),
        base,
        "tool order/duplicates canonicalized away"
    );
    // Mode flip flips the hash (frozen arm != default arm).
    let mut readonly = inputs();
    readonly.lesson_store_mode = LessonStoreMode::ReadOnly;
    assert_ne!(
        compute_config_hash(&readonly),
        base,
        "mode change -> new hash"
    );
    let mut off = inputs();
    off.lesson_store_mode = LessonStoreMode::Off;
    assert_ne!(compute_config_hash(&off), base, "off -> new hash");
    // A store change (snapshot) flips the hash.
    let mut other_store = inputs();
    other_store.store_snapshot_hash = "snapshot-b".to_owned();
    assert_ne!(
        compute_config_hash(&other_store),
        base,
        "store snapshot change -> new hash"
    );
    // Every other hashed knob flips it too (spot-check the set).
    let mut m = inputs();
    m.max_steps += 1;
    assert_ne!(compute_config_hash(&m), base, "max_steps");
    let mut m = inputs();
    m.keepalive_enabled = true;
    assert_ne!(compute_config_hash(&m), base, "keepalive");
    let mut m = inputs();
    m.verify_filter_enabled = true;
    assert_ne!(compute_config_hash(&m), base, "verify filter");
    let mut m = inputs();
    m.costly_success_p50_override = Some(10);
    assert_ne!(compute_config_hash(&m), base, "frozen p50");
    let mut m = inputs();
    m.stall_no_progress_steps += 1;
    assert_ne!(compute_config_hash(&m), base, "stall threshold");
    let mut m = inputs();
    m.tool_names.push("shell.run".to_owned());
    assert_ne!(compute_config_hash(&m), base, "toolset");
    // Defaults: ReadWrite mode, no frozen p50 (previous behaviour).
    let default = AgentConfig::default();
    assert_eq!(default.lesson_store_mode, LessonStoreMode::ReadWrite);
    assert_eq!(default.costly_success_p50_override, None);
    // T7B item 2 defaults: effort `high` (was `max`), budgets unlimited.
    assert_eq!(default.reasoning_effort, "high");
    assert_eq!(default.budget.max_turn_tokens, None);
    assert_eq!(default.budget.max_session_tokens, None);
    // W5 T33: default per-call output cap (was provider default).
    assert_eq!(
        default.max_output_tokens,
        Some(DEFAULT_MAX_OUTPUT_TOKENS),
        "documented default cap"
    );
    // Budget/effort/output-cap knobs flip the hash too.
    let mut m = inputs();
    m.budget_max_turn_tokens = Some(1_000);
    assert_ne!(compute_config_hash(&m), base, "turn budget");
    let mut m = inputs();
    m.budget_max_session_tokens = Some(1_000);
    assert_ne!(compute_config_hash(&m), base, "session budget");
    let mut m = inputs();
    m.reasoning_effort = "max".to_owned();
    assert_ne!(compute_config_hash(&m), base, "reasoning effort");
    let mut m = inputs();
    m.max_output_tokens = Some(512);
    assert_ne!(compute_config_hash(&m), base, "max_output_tokens");
}

#[test]
fn agent_config_hash_tracks_lesson_store_snapshot() {
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let lesson_id = seed_lesson(
        &memory,
        "hash-tracking advice for `crates/foo/bar.rs` snapshot hash",
        "",
        primecortex_memory::LessonTrigger::TaskStart,
        None,
        false,
    );
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(round_scripted(vec![None])), registry(), cfg);
    let before = agent.config_hash();
    memory
        .lock()
        .expect("lock")
        .record_injection(&lesson_id, true, true)
        .expect("counter move");
    let after = agent.config_hash();
    assert_ne!(
        before, after,
        "a counter move changes the snapshot inside the config hash"
    );
    // No store attached: config_hash still works (empty-store hash).
    let storeless = Agent::new(
        Arc::new(round_scripted(vec![None])),
        registry(),
        AgentConfig::default(),
    );
    assert_eq!(storeless.config_hash().len(), 64);
}
