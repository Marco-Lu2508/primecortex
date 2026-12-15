//! Agent tests: context_injection.

use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;

use primecortex_provider::fake::FakeProvider;
use primecortex_tools::ToolContext;

use super::super::*;

use super::common::*;

pub(super) fn seeded_playbook_store(
    bullet: &str,
) -> (Arc<Mutex<primecortex_memory::MemoryStore>>, String) {
    let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
    let entry = primecortex_memory::PlaybookEntry {
        id: String::new(),
        heading: "Testing".into(),
        bullet: bullet.to_owned(),
        helpful: 0,
        harmful: 0,
        updated_at: 1_700_000_000,
    };
    let id = primecortex_memory::save_playbook_entry(&store, &entry).expect("seed playbook");
    (Arc::new(Mutex::new(store)), id)
}

pub(super) fn seeded_reflection(
    store: &crate::session_store::SessionStore,
    session: &str,
    text: &str,
) {
    store
        .add_reflection(&crate::reflect::Reflection {
            session_id: session.to_owned(),
            trigger: crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
            text: text.to_owned(),
            evidence_ids: Vec::new(),
            created_at: 1_700_000_000,
        })
        .expect("seed reflection");
}

pub(super) fn flaky_skill_registry() -> Arc<Mutex<primecortex_skills::SkillRegistry>> {
    let mut reg = primecortex_skills::SkillRegistry::new();
    reg.insert(primecortex_skills::SkillDocument {
        name: "flaky-tests".into(),
        description: "flaky".into(),
        when_to_use: vec!["flaky".into()],
        version: 1,
        status: primecortex_types::SkillStatus::Active,
        unverified: true,
        eval_score: None,
        scope: None,
        composition: Vec::new(),
        instructions: "SKILL-BODY-MARKER: reproduce the race 20 times before patching.".into(),
        extra: std::collections::BTreeMap::new(),
    });
    Arc::new(Mutex::new(reg))
}

#[tokio::test]
async fn soul_and_context_files_reach_the_system_prompt() {
    use std::sync::Mutex;
    let dir = temp_dir("soul-prompt");
    std::fs::write(dir.join("SOUL.md"), "SOUL-IDENTITY-TEXT").expect("soul");
    std::fs::write(dir.join("AGENTS.md"), "AGENTS-RULES-TEXT").expect("agents");
    let captured: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    struct CapProvider(Arc<Mutex<Vec<String>>>);
    #[async_trait::async_trait]
    impl Provider for CapProvider {
        fn slug(&self) -> &str {
            "cap"
        }
        fn default_model(&self) -> &str {
            "cap-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            if let Ok(mut g) = self.0.lock() {
                g.push(req.system.clone());
            }
            let events = vec![
                Ok(ProviderEvent::TextDelta("ok".to_owned())),
                Ok(ProviderEvent::Done {
                    finish_reason: "stop".to_owned(),
                    prompt_tokens: Some(1),
                    completion_tokens: Some(1),
                }),
            ];
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    let agent = Agent::new(
        Arc::new(CapProvider(Arc::clone(&captured))),
        registry(),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-soul".into(),
    };
    let mut history = Vec::new();
    let _ = agent
        .run_turn(&mut history, "hi", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert!(!seen.is_empty(), "provider must have been called");
    let system = &seen[0];
    assert!(
        system.contains("SOUL-IDENTITY-TEXT"),
        "SOUL must reach system prompt: {system}"
    );
    assert!(
        system.contains("AGENTS-RULES-TEXT"),
        "AGENTS.md must reach system prompt: {system}"
    );
    assert!(
        system.find("SOUL-IDENTITY-TEXT").expect("soul")
            < system.find("AGENTS-RULES-TEXT").expect("agents"),
        "SOUL must come before AGENTS.md: {system}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn reflection_from_previous_turn_reaches_next_turn_prompt() {
    // Turn 1 is a QUIET turn (empty reply) opened by a user
    // correction (verified signal, T9): reflection fires and
    // turn 2's worker prompt (captured) must contain it. The SAME
    // agent config carries the store, so this exercises the real
    // production path (attach via AgentConfig in the CLI).
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    struct Cap {
        captured: Arc<Mutex<Vec<String>>>,
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl Provider for Cap {
        fn slug(&self) -> &str {
            "cap-rec"
        }
        fn default_model(&self) -> &str {
            "cap-rec-model"
        }
        async fn stream(
            &self,
            req: CompletionRequest,
        ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>>
        {
            if let Ok(mut g) = self.captured.lock() {
                // Record system + all message texts (the request the
                // worker actually sees on stream call).
                let mut blob = req.system.clone();
                for m in &req.messages {
                    blob.push_str(&m.plain_text());
                }
                g.push(blob);
            }
            // First call: empty reply + clean stop => quiet stop
            // (the reflection trigger). Later calls answer "ok".
            let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
            let mut events = Vec::new();
            if !first {
                events.push(Ok(ProviderEvent::TextDelta("ok".to_owned())));
            }
            events.push(Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }));
            Ok(Box::pin(futures::stream::iter(events)))
        }
    }
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        reflector_provider: Some(Arc::new(CountingProvider {
            text: "REFLECT-MARKER: reproduce races before patching.".to_owned(),
            calls: AtomicUsize::new(0),
        }) as Arc<dyn primecortex_provider::Provider>),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(Cap {
            captured: Arc::clone(&captured),
            calls: std::sync::atomic::AtomicUsize::new(0),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refl-e2e".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "no, fix the flaky test differently", &ctx)
        .await
        .expect("turn 1");
    // Reflector ran post-turn (fake text persisted).
    let stored = store.list_reflections("s-refl-e2e", 10).expect("list");
    assert_eq!(stored.len(), 1, "one reflection after turn 1");
    assert!(
        stored[0].text.contains("REFLECT-MARKER"),
        "{}",
        stored[0].text
    );
    assert_eq!(
        stored[0].trigger,
        crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" }
    );
    // Turn 2: the worker prompt must carry the reflection.
    agent
        .run_turn(&mut history, "again please", &ctx)
        .await
        .expect("turn 2");
    let seen = captured.lock().expect("captured").clone();
    assert!(
        seen.len() >= 2,
        "worker called at least twice: {}",
        seen.len()
    );
    let turn2_system = &seen[1];
    assert!(
        turn2_system.contains("REFLECT-MARKER"),
        "reflection must reach turn-2 prompt: {turn2_system}"
    );
    assert!(
        turn2_system.contains("## Reflections from earlier turns"),
        "reflection section header: {turn2_system}"
    );
}

#[tokio::test]
async fn dynamic_skill_context_keeps_system_prefix_identical_across_turns() {
    // Two turns picking DIFFERENT skills must produce byte-identical
    // system prompts (cache stability); the differing dynamic
    // context rides in each turn's user-message suffix only, and
    // the persisted history stays clean.
    let mut reg = primecortex_skills::SkillRegistry::new();
    reg.insert(primecortex_skills::SkillDocument {
        name: "flaky-tests".into(),
        description: "flaky".into(),
        when_to_use: vec!["flaky".into()],
        version: 1,
        status: primecortex_types::SkillStatus::Active,
        unverified: true,
        eval_score: None,
        scope: None,
        composition: Vec::new(),
        instructions: "FLAKY-BODY-MARKER: reproduce the race first.".into(),
        extra: std::collections::BTreeMap::new(),
    });
    reg.insert(primecortex_skills::SkillDocument {
        name: "deploy-guide".into(),
        description: "deploy".into(),
        when_to_use: vec!["deploy".into()],
        version: 1,
        status: primecortex_types::SkillStatus::Active,
        unverified: true,
        eval_score: None,
        scope: None,
        composition: Vec::new(),
        instructions: "DEPLOY-BODY-MARKER: ship behind the flag.".into(),
        extra: std::collections::BTreeMap::new(),
    });
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        skill_registry: Some(Arc::new(Mutex::new(reg))),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-dyn-stable".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "the flaky tests fail again", &ctx)
        .await
        .expect("turn 1");
    agent
        .run_turn(&mut history, "deploy the release please", &ctx)
        .await
        .expect("turn 2");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 2, "two worker calls: {seen:?}");
    assert_eq!(
        seen[0].0, seen[1].0,
        "system prefix must be identical across turns with different skills"
    );
    assert!(
        !seen[0].0.contains("FLAKY-BODY-MARKER") && !seen[0].0.contains("DEPLOY-BODY-MARKER"),
        "no dynamic skill text in the stable system: {}",
        seen[0].0
    );
    assert!(
        seen[0].1.contains("FLAKY-BODY-MARKER"),
        "turn 1 suffix carries the flaky skill: {}",
        seen[0].1
    );
    assert!(
        seen[1].1.contains("DEPLOY-BODY-MARKER"),
        "turn 2 suffix carries the deploy skill: {}",
        seen[1].1
    );
    let persisted = history
        .iter()
        .map(|m| m.plain_text())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !persisted.contains("FLAKY-BODY-MARKER") && !persisted.contains("DEPLOY-BODY-MARKER"),
        "persisted history stays clean (injection is request-only): {persisted}"
    );
}

#[tokio::test]
async fn memory_recall_injected_and_outcome_recorded() {
    // Seed a Fact the prompt will match via FTS.
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let entry_id = {
        let guard = memory.lock().expect("lock");
        let mut e = primecortex_types::MemoryEntry::new(
            primecortex_types::MemoryKind::Fact,
            "flaky race fix verification steps",
        );
        e.importance = Some(7);
        guard.upsert(&e).expect("seed fact")
    };
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-recall".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "fix the flaky race", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1);
    assert!(
        !seen[0].0.contains("flaky race fix verification"),
        "recall must not pollute the stable system: {}",
        seen[0].0
    );
    assert!(
        seen[0].1.contains("## Relevant memory")
            && seen[0].1.contains("flaky race fix verification steps"),
        "recall rides in the user suffix: {}",
        seen[0].1
    );
    // MemRL second half: clean turn without tool errors -> reward
    // 1.0 -> Q moves 0.5 -> 0.55.
    let guard = memory.lock().expect("lock");
    let stored = guard.get(&entry_id).expect("get").expect("seeded entry");
    let q = stored.q_utility.expect("utility recorded");
    assert!(
        (q - 0.55).abs() < 1e-4,
        "reward 1.0 from neutral 0.5 => 0.55, got {q}"
    );
}

#[tokio::test]
async fn playbook_fresh_load_wins_over_snapshot_and_attribution_counts() {
    use primecortex_provider::fake::FakeProvider;
    let stale = primecortex_memory::PlaybookEntry {
        id: "stale-id".into(),
        heading: "Testing".into(),
        bullet: "STALE-SNAPSHOT-BULLET".into(),
        helpful: 0,
        harmful: 0,
        updated_at: 1,
    };
    // (a) Freshness: store content renders, snapshot does not.
    let (memory, seeded_id) = seeded_playbook_store("SEEDED-BULLET-MARKER");
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory)),
        playbook: Some(vec![stale.clone()]),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-playbook-fresh".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hello", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1);
    assert!(
        seen[0].1.contains("SEEDED-BULLET-MARKER"),
        "fresh store bullet must render: {}",
        seen[0].1
    );
    assert!(
        !seen[0].1.contains("STALE-SNAPSHOT-BULLET"),
        "stale snapshot bullet must not render over the fresh load: {}",
        seen[0].1
    );
    // Neutral clean text turn: no attribution either way.
    {
        let guard = memory.lock().expect("lock");
        let entries = primecortex_memory::load_playbook(&guard).expect("load");
        let seeded = entries.iter().find(|e| e.id == seeded_id).expect("seeded");
        assert_eq!(
            (seeded.helpful, seeded.harmful),
            (0, 0),
            "neutral touches nothing"
        );
    }
    // (b) Verified success (executed tool, clean): helpful +1.
    let dir = temp_dir("playbook-attr");
    std::fs::write(dir.join("note.txt"), "body").expect("fixture");
    let (memory_b, id_b) = seeded_playbook_store("success bullet");
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory_b)),
        ..AgentConfig::default()
    };
    let provider = round_scripted(vec![
        Some(call_req(
            "c1",
            "fs.read",
            serde_json::json!({"path": "note.txt"}),
        )),
        None,
    ]);
    let agent = Agent::new(Arc::new(provider), registry(), cfg);
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-playbook-success".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "read it", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.tools_run, vec!["fs.read".to_owned()]);
    {
        let guard = memory_b.lock().expect("lock");
        let entries = primecortex_memory::load_playbook(&guard).expect("load");
        let seeded = entries.iter().find(|e| e.id == id_b).expect("seeded");
        assert_eq!(
            (seeded.helpful, seeded.harmful),
            (1, 0),
            "verified success bumps helpful"
        );
    }
    // (c) Failure turn (quiet stop): harmful +1.
    let (memory_c, id_c) = seeded_playbook_store("failure bullet");
    let cfg = AgentConfig {
        profile_store: Some(Arc::clone(&memory_c)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(FakeProvider::text_only("")), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-playbook-failure".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "do it", &ctx)
        .await
        .expect("turn");
    assert!(out.quiet_stop, "{out:?}");
    {
        let guard = memory_c.lock().expect("lock");
        let entries = primecortex_memory::load_playbook(&guard).expect("load");
        let seeded = entries.iter().find(|e| e.id == id_c).expect("seeded");
        assert_eq!(
            (seeded.helpful, seeded.harmful),
            (0, 1),
            "failure turn bumps harmful"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn dynamic_context_assembly_budget_and_priority() {
    let small = assemble_dynamic_context("PREF", "SKILL", "REC", "PLAY", "REFL");
    assert_eq!(small, "PREFSKILLRECPLAYREFL");
    let prefs = "p".repeat(MAX_DYNAMIC_CONTEXT_CHARS - 1_000);
    let skills = "s".repeat(2_000);
    let recall = "r".repeat(2_000);
    let playbook = "b".repeat(2_000);
    let reflections = "f".repeat(2_000);
    let out = assemble_dynamic_context(&prefs, &skills, &recall, &playbook, &reflections);
    assert_eq!(out.chars().count(), MAX_DYNAMIC_CONTEXT_CHARS);
    assert!(out.starts_with(&prefs), "highest priority survives whole");
    let tail: String = out
        .chars()
        .skip(MAX_DYNAMIC_CONTEXT_CHARS - 1_000)
        .collect();
    assert!(
        tail.chars().all(|c| c == 's'),
        "second priority (skills) fills the rest, lower ones truncated away: {tail:?}"
    );
    assert!(!out.contains('r') && !out.contains('b') && !out.contains('f'));
}

#[test]
fn injection_budget_planner_greedy_skip_and_token_estimate() {
    let cand = |chars: usize| InjectionCandidate {
        kind: "skill",
        item_id: format!("i{chars}"),
        provenance: "store",
        chars,
    };
    let plan = plan_injection_budget(
        &[cand(100), cand(5_950), cand(50), cand(6_001)],
        MAX_LEARNED_CONTEXT_CHARS,
    );
    assert_eq!(
        plan,
        vec![true, false, true, false],
        "greedy in priority order: a skipped big item does not block later small ones; \
         an item larger than the whole budget never fits"
    );
    assert_eq!(MAX_LEARNED_CONTEXT_CHARS, 6_000);
    assert_eq!(MAX_DYNAMIC_CONTEXT_CHARS, MAX_LEARNED_CONTEXT_CHARS);
    assert_eq!(MAX_LEARNED_CONTEXT_TOKEN_ESTIMATE, 1_500);
    assert_eq!(estimate_learned_context_tokens(6_000), 1_500);
    assert_eq!(estimate_learned_context_tokens(0), 0);
    assert_eq!(estimate_learned_context_tokens(5), 2, "chars/4, ceiling");
}

#[tokio::test]
async fn injection_log_records_playbook_skill_recall_pref_and_reflection_ids() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let (pref_id, fact_id, playbook_id) = {
        let guard = memory.lock().expect("lock");
        let mut pref = primecortex_types::MemoryEntry::new(
            primecortex_types::MemoryKind::Preference,
            "prefers terse replies",
        );
        pref.importance = Some(7);
        let pref_id = guard.upsert(&pref).expect("seed pref").to_string();
        let mut fact = primecortex_types::MemoryEntry::new(
            primecortex_types::MemoryKind::Fact,
            "flaky race fix verification steps",
        );
        fact.importance = Some(7);
        let fact_id = guard.upsert(&fact).expect("seed fact").to_string();
        let entry = primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Testing".into(),
            // No prompt tokens (the/flaky/tests/fail/again) so FTS
            // recall cannot pick the bullet up as a recall hit.
            bullet: "zebra umbrella checks singularly".into(),
            helpful: 0,
            harmful: 0,
            updated_at: 1_700_000_000,
        };
        let playbook_id =
            primecortex_memory::save_playbook_entry(&guard, &entry).expect("seed playbook");
        (pref_id, fact_id, playbook_id)
    };
    seeded_reflection(
        &store,
        "s-injectlog",
        "REFLMARKER reproduce before patching",
    );
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        skill_registry: Some(flaky_skill_registry()),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-injectlog".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "the flaky tests fail again", &ctx)
        .await
        .expect("turn");
    // Sanity: the items really reached the prompt (suffix).
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1, "one provider call: {seen:?}");
    for marker in [
        "prefers terse replies",
        "flaky-tests",
        "flaky race fix verification steps",
        "zebra umbrella checks singularly",
        "REFLMARKER reproduce before patching",
    ] {
        assert!(seen[0].1.contains(marker), "prompt must carry {marker:?}");
    }
    // The log: one row per candidate, correct ids/kinds, all
    // included under budget, store provenance, turn 1 step 0.
    let rows = store
        .turn_injections("s-injectlog")
        .expect("read injections");
    let find = |kind: &str| {
        rows.iter()
            .find(|r| r.kind == kind)
            .unwrap_or_else(|| panic!("no {kind} row in {rows:?}"))
    };
    let (r_pref, r_skill, r_recall, r_play, r_refl) = (
        find("preference"),
        find("skill"),
        find("recall"),
        find("playbook"),
        find("reflection"),
    );
    assert_eq!(r_pref.item_id, pref_id);
    assert_eq!(r_skill.item_id, "flaky-tests");
    assert_eq!(r_recall.item_id, fact_id);
    assert_eq!(r_play.item_id, playbook_id);
    assert!(
        r_refl.item_id.starts_with("reflection:"),
        "reflections have no store id -> synthetic hash id: {}",
        r_refl.item_id
    );
    for row in [&r_pref, &r_skill, &r_recall, &r_play, &r_refl] {
        assert!(row.included, "under-budget item included: {row:?}");
        assert_eq!(row.provenance, "store", "{row:?}");
        assert_eq!((row.turn_index, row.step), (1, 0), "{row:?}");
        assert!(row.chars > 0, "{row:?}");
    }
    let included_chars: i64 = rows.iter().filter(|r| r.included).map(|r| r.chars).sum();
    assert!(
        included_chars <= i64::try_from(MAX_LEARNED_CONTEXT_CHARS).expect("fits i64"),
        "included estimates respect the hard cap: {included_chars}"
    );
}

#[tokio::test]
async fn injection_budget_drops_lowest_priority_and_logs_the_drop() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let mut recall_ids = Vec::new();
    {
        let guard = memory.lock().expect("lock");
        let mut pref = primecortex_types::MemoryEntry::new(
            primecortex_types::MemoryKind::Preference,
            "PREFMARKER prefers terse replies",
        );
        pref.importance = Some(7);
        guard.upsert(&pref).expect("seed pref");
        // Three ~2.5k recall facts: pref + first two fit the
        // 6_000 budget, the third (and everything below recall
        // priority) must be dropped whole and logged.
        for i in 0..3 {
            let mut fact = primecortex_types::MemoryEntry::new(
                primecortex_types::MemoryKind::Fact,
                format!("flaky rec{i} {}", "x".repeat(2_500)),
            );
            fact.importance = Some(7);
            recall_ids.push(guard.upsert(&fact).expect("seed fact").to_string());
        }
        let entry = primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Testing".into(),
            bullet: format!("PBMARKER {}", "b".repeat(2_000)),
            helpful: 0,
            harmful: 0,
            updated_at: 1_700_000_000,
        };
        primecortex_memory::save_playbook_entry(&guard, &entry).expect("seed playbook");
    }
    seeded_reflection(
        &store,
        "s-inject-budget",
        &format!("REFLMARKER {}", "r".repeat(1_500)),
    );
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-inject-budget".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "flaky", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].1.contains("PREFMARKER"), "highest priority renders");
    assert!(
        !seen[0].1.contains("PBMARKER") && !seen[0].1.contains("REFLMARKER"),
        "over-budget low-priority items must not render: {}",
        seen[0].1.chars().take(300).collect::<String>()
    );
    let prompt_chars = seen[0].1.chars().count();
    assert!(
        prompt_chars <= 20_000,
        "sanity bound on captured prompt (no markers above is the real assert): {prompt_chars}"
    );
    let rows = store
        .turn_injections("s-inject-budget")
        .expect("read injections");
    let by_kind = |kind: &str| rows.iter().filter(|r| r.kind == kind).collect::<Vec<_>>();
    assert!(by_kind("preference")[0].included, "pref survives: {rows:?}");
    let recall_rows = by_kind("recall");
    assert_eq!(
        recall_rows.len(),
        3,
        "all three candidates logged: {rows:?}"
    );
    assert_eq!(
        recall_rows.iter().filter(|r| r.included).count(),
        2,
        "exactly two of three big recalls fit: {rows:?}"
    );
    assert!(
        recall_rows.iter().all(|r| recall_ids.contains(&r.item_id)),
        "recall rows carry the seeded ids: {rows:?}"
    );
    for kind in ["playbook", "reflection"] {
        let dropped = by_kind(kind);
        assert_eq!(dropped.len(), 1, "one {kind} candidate: {rows:?}");
        assert!(
            !dropped[0].included && dropped[0].chars > 0,
            "{kind} dropped by budget and logged as such: {rows:?}"
        );
    }
    let included_chars: i64 = rows.iter().filter(|r| r.included).map(|r| r.chars).sum();
    assert!(
        included_chars <= i64::try_from(MAX_LEARNED_CONTEXT_CHARS).expect("fits i64"),
        "hard cap respected: {included_chars} <= {}",
        MAX_LEARNED_CONTEXT_CHARS
    );
}

#[tokio::test]
async fn injection_log_empty_when_no_learning_configured() {
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    let cfg = AgentConfig {
        // Store attached (so the log COULD be read) but no
        // playbook/skills/profile/reflections content at all.
        reflections: Some(Arc::clone(&store)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(primecortex_provider::fake::FakeProvider::text_only("done")),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-inject-empty".into(),
    };
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "hello", &ctx)
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    assert!(
        store
            .turn_injections("s-inject-empty")
            .expect("read injections")
            .is_empty(),
        "no candidates -> no rows (never a fabricated log line)"
    );
}

// --- pc16: scoped lesson-store wiring (fake providers only) ---

#[tokio::test]
async fn skill_text_reaches_turn_prompt_when_matching() {
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let cfg = AgentConfig {
        skill_registry: Some(flaky_skill_registry()),
        ..AgentConfig::default()
    };
    let agent = Agent::new(Arc::new(CapSys(Arc::clone(&captured))), registry(), cfg);
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-skill-inject".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "the flaky tests fail again", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert!(!seen.is_empty(), "provider must have been called");
    let (system, messages) = &seen[0];
    // Dynamic skill context rides in the user-message suffix, NOT
    // in the stable system prefix (cache stability).
    assert!(
        !system.contains("## Relevant skills"),
        "skills must not pollute the stable system prompt: {system}"
    );
    assert!(
        messages.contains("## Relevant skills"),
        "skills section must reach the turn prompt (user suffix): {messages}"
    );
    assert!(
        messages.contains("- flaky-tests (score 1.00): flaky"),
        "name+description line: {messages}"
    );
    assert!(
        messages.contains("SKILL-BODY-MARKER"),
        "top-1 full text (score 1.0 >= threshold): {messages}"
    );
}

#[tokio::test]
async fn no_skill_registry_no_skills_section() {
    let captured = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let agent = Agent::new(
        Arc::new(CapSys(Arc::clone(&captured))),
        registry(),
        AgentConfig::default(), // skill_registry: None (the LEARNING=0 shape)
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-skill-none".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "the flaky tests fail again", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    assert!(!seen.is_empty(), "provider must have been called");
    let (system, messages) = &seen[0];
    assert!(
        !system.contains("## Relevant skills") && !messages.contains("## Relevant skills"),
        "no registry -> no skills section anywhere (bit-stable): {system} | {messages}"
    );
    assert!(
        !system.contains("SKILL-BODY-MARKER") && !messages.contains("SKILL-BODY-MARKER"),
        "no registry -> no skill text: {system} | {messages}"
    );
}

#[tokio::test]
async fn context_files_are_frozen_per_session_until_reload_or_new_session() {
    // Item 7: context files load once per (session, cwd); a
    // mid-session edit does not bust the prompt. A new session id
    // or an explicit reload picks the edit up.
    let ws = temp_dir("ctx-frozen");
    std::fs::write(ws.join("AGENTS.md"), "AGENTS-V1-MARKER").expect("agents v1");
    let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
    let agent = Agent::new(
        Arc::new(CapSys(captured.clone())),
        registry(),
        AgentConfig::default(),
    );
    let cwd = ws.to_string_lossy().into_owned();
    let make_ctx = |session: &str| ToolContext {
        cwd: cwd.clone(),
        session_id: session.to_owned(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "go", &make_ctx("sess-1"))
        .await
        .expect("turn 1");
    std::fs::write(ws.join("AGENTS.md"), "AGENTS-V2-MARKER").expect("agents v2");
    agent
        .run_turn(&mut history, "go", &make_ctx("sess-1"))
        .await
        .expect("turn 2");
    let seen: Vec<String> = captured
        .lock()
        .expect("captured")
        .iter()
        .map(|(system, _)| system.clone())
        .collect();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(
        seen[0].contains("AGENTS-V1-MARKER"),
        "turn 1 loads v1: {}",
        seen[0]
    );
    assert!(
        seen[1].contains("AGENTS-V1-MARKER") && !seen[1].contains("AGENTS-V2-MARKER"),
        "mid-session edit must not bust the frozen prompt: {}",
        seen[1]
    );

    // New session id -> fresh load picks up v2.
    agent
        .run_turn(&mut history, "go", &make_ctx("sess-2"))
        .await
        .expect("turn 3");
    // Explicit reload drops the cache -> sess-1 also sees v2 next.
    agent.reload_context_files();
    agent
        .run_turn(&mut history, "go", &make_ctx("sess-1"))
        .await
        .expect("turn 4");
    let seen: Vec<String> = captured
        .lock()
        .expect("captured")
        .iter()
        .map(|(system, _)| system.clone())
        .collect();
    assert!(
        seen[2].contains("AGENTS-V2-MARKER"),
        "new session loads v2: {}",
        seen[2]
    );
    assert!(
        seen[3].contains("AGENTS-V2-MARKER"),
        "after reload sess-1 loads v2: {}",
        seen[3]
    );
    let _ = std::fs::remove_dir_all(&ws);
}

/// Wave 4 item 11 rig: seed one reflection with an explicit trigger
/// and timestamp (list ordering is created_at desc, id desc).
fn seed_reflection_at(
    store: &crate::session_store::SessionStore,
    session: &str,
    trigger: crate::reflect::ReflectionTrigger,
    text: &str,
    created_at: i64,
) {
    store
        .add_reflection(&crate::reflect::Reflection {
            session_id: session.to_owned(),
            trigger,
            text: text.to_owned(),
            evidence_ids: Vec::new(),
            created_at,
        })
        .expect("seed reflection");
}

/// Text-only provider capturing every request blob (system +
/// messages), for reflection-injection prompt assertions.
struct BlobCap {
    captured: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for BlobCap {
    fn slug(&self) -> &str {
        "blob-cap"
    }
    fn default_model(&self) -> &str {
        "blob-cap-model"
    }
    async fn stream(
        &self,
        req: CompletionRequest,
    ) -> Result<std::pin::Pin<Box<dyn futures::Stream<Item = Result<ProviderEvent>> + Send>>> {
        let mut blob = req.system.clone();
        for m in &req.messages {
            blob.push_str(&m.plain_text());
        }
        if let Ok(mut g) = self.captured.lock() {
            g.push(blob);
        }
        let events = vec![
            Ok(ProviderEvent::TextDelta("ok".to_owned())),
            Ok(ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn reflection_rows(
    store: &crate::session_store::SessionStore,
    session: &str,
) -> Vec<crate::session_store::TurnInjection> {
    store
        .turn_injections(session)
        .expect("read injections")
        .into_iter()
        .filter(|r| r.kind == "reflection")
        .collect()
}

#[tokio::test]
async fn reflection_dose_one_newest_eligible_and_row_logged() {
    // Wave 4 item 11: at most 1 reflection per turn (the newest
    // eligible one), logged as an included injection row.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    for (marker, at) in [("REFL-OLD", 100), ("REFL-MID", 200), ("REFL-NEWEST", 300)] {
        seed_reflection_at(
            &store,
            "s-refl-dose",
            crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
            marker,
            at,
        );
    }
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(BlobCap {
            captured: Arc::clone(&captured),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refl-dose".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hello", &ctx)
        .await
        .expect("turn");
    let seen = captured.lock().expect("captured").clone();
    let blob = seen.join("\n");
    assert!(blob.contains("REFL-NEWEST"), "newest renders: {blob}");
    assert!(
        !blob.contains("REFL-MID"),
        "dose 1: mid not rendered: {blob}"
    );
    assert!(
        !blob.contains("REFL-OLD"),
        "dose 1: old not rendered: {blob}"
    );
    let rows = reflection_rows(&store, "s-refl-dose");
    assert_eq!(rows.len(), 1, "exactly one reflection row: {rows:?}");
    assert!(rows[0].included, "picked reflection included: {rows:?}");
}

#[tokio::test]
async fn unverified_reflection_shadow_logged_eligible_older_renders() {
    // Wave 4 item 11: a Manual (unverified-trigger) reflection is
    // never injected and logs a shadow row; the newest ELIGIBLE
    // reflection below it renders instead.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    seed_reflection_at(
        &store,
        "s-refl-shadow",
        crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
        "REFL-ELIGIBLE-OLDER",
        100,
    );
    seed_reflection_at(
        &store,
        "s-refl-shadow",
        crate::reflect::ReflectionTrigger::Manual,
        "REFL-UNVERIFIED-NEWER",
        200,
    );
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(BlobCap {
            captured: Arc::clone(&captured),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refl-shadow".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hello", &ctx)
        .await
        .expect("turn");
    let blob = captured.lock().expect("captured").join("\n");
    assert!(
        blob.contains("REFL-ELIGIBLE-OLDER"),
        "eligible older renders: {blob}"
    );
    assert!(
        !blob.contains("REFL-UNVERIFIED-NEWER"),
        "unverified never renders: {blob}"
    );
    let rows = reflection_rows(&store, "s-refl-shadow");
    assert!(
        rows.iter()
            .any(|r| !r.included && r.provenance == "store:shadow"),
        "unverified logs a shadow row: {rows:?}"
    );
    assert!(
        rows.iter().any(|r| r.included),
        "eligible pick logs an included row: {rows:?}"
    );
}

#[tokio::test]
async fn reflection_not_injected_when_learning_off() {
    // Wave 4 item 11: learning disabled (lesson-store mode Off) ->
    // nothing injected even with a store attached and an eligible
    // reflection waiting.
    let store =
        Arc::new(crate::session_store::SessionStore::in_memory().expect("reflection store"));
    seed_reflection_at(
        &store,
        "s-refl-off",
        crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
        "REFL-SHOULD-NOT-RENDER",
        100,
    );
    let captured = Arc::new(Mutex::new(Vec::<String>::new()));
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        lesson_store_mode: LessonStoreMode::Off,
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(BlobCap {
            captured: Arc::clone(&captured),
        }),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-refl-off".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "hello", &ctx)
        .await
        .expect("turn");
    let blob = captured.lock().expect("captured").join("\n");
    assert!(
        !blob.contains("REFL-SHOULD-NOT-RENDER"),
        "learning off injects nothing: {blob}"
    );
    assert!(
        reflection_rows(&store, "s-refl-off")
            .iter()
            .all(|r| !r.included),
        "no included reflection rows when off"
    );
}

#[tokio::test]
async fn oversized_reflection_budget_dropped_lesson_still_renders() {
    // Wave 4 item 11 + dedicated budget: an eligible reflection
    // whose line alone exceeds the 1,200-char lesson budget logs
    // `store:budget` and does not render; the budget stays intact
    // for the lesson injected mid-turn (shared budget, lessons not
    // starved by the dropped reflection).
    let store = Arc::new(crate::session_store::SessionStore::in_memory().expect("session store"));
    seed_reflection_at(
        &store,
        "s-refl-budget",
        crate::reflect::ReflectionTrigger::TurnOutcome { outcome: "failure" },
        &"r".repeat(1_300),
        100,
    );
    let memory = Arc::new(Mutex::new(
        primecortex_memory::MemoryStore::in_memory().expect("memory"),
    ));
    let dir = temp_dir("refl-budget");
    std::fs::create_dir_all(dir.join("crates/foo")).expect("fixture dirs");
    std::fs::write(dir.join("crates/foo/widget.rs"), "widget body").expect("fixture");
    seed_lesson(
        &memory,
        "BUDGETSHARE verify widget_check_symbol in crates/foo/widget.rs",
        "crates/foo/**",
        primecortex_memory::LessonTrigger::FirstTouch,
        None,
        true,
    );
    let cfg = AgentConfig {
        reflections: Some(Arc::clone(&store)),
        profile_store: Some(Arc::clone(&memory)),
        ..AgentConfig::default()
    };
    let agent = Agent::new(
        Arc::new(round_scripted(vec![
            Some(call_req(
                "c1",
                "fs.read",
                serde_json::json!({ "path": "crates/foo/widget.rs" }),
            )),
            None,
        ])),
        registry(),
        cfg,
    );
    let ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "s-refl-budget".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "inspect", &ctx)
        .await
        .expect("turn");
    let rows = reflection_rows(&store, "s-refl-budget");
    assert!(
        rows.iter()
            .any(|r| !r.included && r.provenance == "store:budget"),
        "oversized reflection budget-dropped: {rows:?}"
    );
    let all_rows = store.turn_injections("s-refl-budget").expect("rows");
    assert!(
        all_rows.iter().any(|r| r.kind == "lesson" && r.included),
        "lesson still renders from the intact dedicated budget: {all_rows:?}"
    );
}

#[tokio::test]
async fn context_cache_evicts_oldest_beyond_cap() {
    // CORE-17 regression: the per-session context cache inserted on
    // every (session_id, cwd) and was only ever cleared wholesale —
    // a long-lived agent across thousands of sessions retained
    // every entry forever. Past the cap the oldest must evict.
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ok"));
    let agent = Agent::new(provider, registry(), AgentConfig::default());
    for i in 0..70 {
        agent
            .session_context(&format!("sess-evict-{i}"), "/tmp")
            .await;
    }
    let guard = agent.context_cache.lock().expect("cache");
    assert!(
        guard.len() <= 64,
        "cache must stay bounded, got {} entries",
        guard.len()
    );
    assert!(
        guard.contains_key(&("sess-evict-69".to_owned(), "/tmp".to_owned())),
        "newest entry retained"
    );
    assert!(
        !guard.contains_key(&("sess-evict-0".to_owned(), "/tmp".to_owned())),
        "oldest entry evicted"
    );
}

#[tokio::test]
async fn agent_url_fetcher_expands_at_url_in_turn() {
    // CORE-18 regression: `prepare_turn` always expanded with
    // `fetcher: None`, so `@url:` dead-ended on every agent surface.
    // With a fetcher attached it expands in-turn like `@file`.
    struct FakeFetch;
    #[async_trait::async_trait]
    impl crate::context::UrlFetcher for FakeFetch {
        async fn fetch_text(&self, url: &str) -> primecortex_types::Result<String> {
            Ok(format!("fetched-body-for-{url}"))
        }
    }
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ok"));
    let agent = Agent::new(provider, registry(), AgentConfig::default())
        .with_url_fetcher(Arc::new(FakeFetch));
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-urlfetch".into(),
    };
    let mut history = Vec::new();
    agent
        .run_turn(&mut history, "read @url:https://example.test/page", &ctx)
        .await
        .expect("turn");
    let user_text = history
        .iter()
        .find(|m| m.role == Role::User)
        .map(|m| m.plain_text())
        .expect("user message");
    assert!(
        user_text.contains("fetched-body-for-https://example.test/page"),
        "fetched content in user message: {user_text}"
    );
    assert!(!user_text.contains("unresolved"), "{user_text}");
}
