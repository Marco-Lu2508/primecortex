//! Learning-layer builder tests (env wiring, profile resolution, flag forms).

use super::*;

#[test]
fn attach_learning_env_and_wiring_serial() {
    // Single serial test: env vars are process-global.
    for (value, expected) in [
        (Some("0"), true),
        (Some("false"), true),
        (Some("OFF"), true),
        (Some("no"), true),
        (Some("1"), false),
        (Some("true"), false),
        (Some("on"), false),
        (None, false),
    ] {
        unsafe {
            match value {
                Some(v) => std::env::set_var("PRIMECORTEX_LEARNING", v),
                None => std::env::remove_var("PRIMECORTEX_LEARNING"),
            }
        }
        assert_eq!(learning_disabled(), expected, "value={value:?}");
    }
    unsafe {
        std::env::remove_var("PRIMECORTEX_LEARNING");
        std::env::remove_var("PRIMECORTEX_PAGE_BUDGET");
        std::env::remove_var("PRIMECORTEX_SIDE_MODEL");
    }
    // T9 opt-in: no env, no flag, no config -> learning OFF, but
    // user skills still attach (G1: skills are capabilities, not
    // learning output). Seed one valid active skill first.
    let dir0 = data_dir(&Flags::default());
    let off_skill_root = dir0.join("skills").join("off-helper");
    std::fs::create_dir_all(&off_skill_root).expect("mkdir off skill");
    std::fs::write(
        off_skill_root.join("SKILL.md"),
        "---\nname: off-helper\ndescription: stabilize flaky tests\nwhen_to_use: flaky\nversion: 1\nstatus: active\neval_score: 0.9\n---\nReproduce races before patching.\n",
    )
    .expect("write off skill");
    let sessions0 = primecortex_cli::open_session_store(&dir0).expect("sessions0");
    let mut cfg_off = primecortex_core::AgentConfig::default();
    attach_learning(
        &mut cfg_off,
        &Flags::default(),
        &sessions0,
        &dir0,
        Arc::new(FakeProvider::text_only("ready")),
    );
    assert!(cfg_off.reflections.is_none(), "default off: no reflections");
    assert!(
        cfg_off.profile_store.is_none(),
        "default off: no profile store"
    );
    assert!(
        cfg_off.skill_registry.is_some(),
        "G1: learning off (default) still attaches user skills"
    );
    assert!(
        cfg_off
            .skill_registry
            .as_ref()
            .and_then(|r| r.lock().ok())
            .is_some_and(|g| g.get("off-helper").is_some()),
        "G1: attached registry carries the seeded skill"
    );
    // --learning flag opts in even with env unset.
    let mut cfg_flag = primecortex_core::AgentConfig::default();
    attach_learning(
        &mut cfg_flag,
        &Flags {
            agent: AgentFlags {
                learning: true,
                ..Default::default()
            },
            ..Flags::default()
        },
        &sessions0,
        &dir0,
        Arc::new(FakeProvider::text_only("ready")),
    );
    assert!(cfg_flag.reflections.is_some(), "--learning flag attaches");
    let _ = std::fs::remove_dir_all(&dir0);
    unsafe {
        std::env::set_var("PRIMECORTEX_LEARNING", "1");
    }
    let dir = data_dir(&Flags::default());
    let sessions = primecortex_cli::open_session_store(&dir).expect("sessions");
    let memory = primecortex_cli::open_memory_store(&dir).expect("memory");
    let mut seeded = primecortex_types::MemoryEntry::new(
        primecortex_types::MemoryKind::Lesson,
        "Testing: reproduce first [helpful=1 harmful=0]",
    );
    seeded.tags = vec!["playbook".to_owned()];
    memory.upsert(&seeded).expect("seed");
    // Seed one ACTIVE skill where the `skills` commands read it
    // (`<data>/skills/<name>/SKILL.md`): attach_learning must
    // wire the registry for turn-start injection.
    let skill_root = dir.join("skills").join("flaky-helper");
    std::fs::create_dir_all(&skill_root).expect("mkdir skill");
    std::fs::write(
        skill_root.join("SKILL.md"),
        "---\nname: flaky-helper\ndescription: stabilize flaky tests\nwhen_to_use: flaky\nversion: 1\nstatus: active\neval_score: 0.9\n---\nReproduce races before patching.\n",
    )
    .expect("write skill");
    let mut cfg = primecortex_core::AgentConfig::default();
    let flags = Flags {
        agent: AgentFlags {
            page_budget: Some(321),
            ..Default::default()
        },
        ..Flags::default()
    };
    attach_learning(
        &mut cfg,
        &flags,
        &sessions,
        &dir,
        Arc::new(FakeProvider::text_only("ready")),
    );
    assert!(cfg.reflections.is_some());
    assert!(cfg.reflector_provider.is_some());
    assert!(
        cfg.profile_store.is_some(),
        "learning on -> profile store attached (same memory open as playbook)"
    );
    assert_eq!(cfg.paging_budget, Some(321));
    let playbook = cfg.playbook.expect("playbook loaded");
    assert_eq!(playbook.len(), 1);
    assert_eq!(playbook[0].heading, "Testing");
    assert!(
        cfg.side_provider.is_none(),
        "PRIMECORTEX_SIDE_MODEL unset -> no side provider (previous behaviour)"
    );
    assert!(
        cfg.skill_registry.is_some(),
        "learning on -> skill registry attached (same data dir as `skills` commands)"
    );
    // Side-call routing (2.3): non-empty PRIMECORTEX_SIDE_MODEL
    // attaches a side provider built on the existing live path
    // (dummy key: building a provider never touches network and
    // the provider is never called here); empty = unset = None.
    unsafe {
        std::env::set_var("PRIMECORTEX_API_KEY", "test-key-never-used");
        std::env::set_var("PRIMECORTEX_SIDE_MODEL", "");
    }
    let mut cfg_empty_side = primecortex_core::AgentConfig::default();
    attach_learning(
        &mut cfg_empty_side,
        &flags,
        &sessions,
        &dir,
        Arc::new(FakeProvider::text_only("ready")),
    );
    assert!(
        cfg_empty_side.side_provider.is_none(),
        "PRIMECORTEX_SIDE_MODEL='' -> no side provider (previous behaviour)"
    );
    unsafe {
        std::env::set_var("PRIMECORTEX_SIDE_MODEL", "cheap-side-model");
    }
    let mut cfg_side = primecortex_core::AgentConfig::default();
    attach_learning(
        &mut cfg_side,
        &flags,
        &sessions,
        &dir,
        Arc::new(FakeProvider::text_only("ready")),
    );
    let side = cfg_side
        .side_provider
        .expect("PRIMECORTEX_SIDE_MODEL set -> side provider attached");
    assert!(
        side.default_model() == "cheap-side-model" || side.slug() == "fake",
        "side provider must carry the side model (fake wire ignores model ids), got slug={} model={}",
        side.slug(),
        side.default_model()
    );
    // Opt-out in same serial test (SIDE_MODEL still set: learning
    // off must still leave the side provider unset).
    unsafe {
        std::env::set_var("PRIMECORTEX_LEARNING", "0");
    }
    let mut cfg2 = primecortex_core::AgentConfig::default();
    attach_learning(
        &mut cfg2,
        &flags,
        &sessions,
        &dir,
        Arc::new(FakeProvider::text_only("ready")),
    );
    assert!(cfg2.reflections.is_none());
    assert!(cfg2.reflector_provider.is_none());
    assert!(cfg2.side_provider.is_none());
    assert!(cfg2.playbook.is_none());
    assert!(
        cfg2.profile_store.is_none(),
        "PRIMECORTEX_LEARNING=0 -> no profile store (no extraction)"
    );
    assert!(
        cfg2.skill_registry.is_some(),
        "G1: PRIMECORTEX_LEARNING=0 still attaches user skills (no learning output, skills are capabilities)"
    );
    assert_eq!(cfg2.paging_budget, None);
    unsafe {
        std::env::remove_var("PRIMECORTEX_LEARNING");
        std::env::remove_var("PRIMECORTEX_SIDE_MODEL");
        std::env::remove_var("PRIMECORTEX_API_KEY");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn lesson_store_env_and_costly_p50_parse_pure() {
    // Pure value parsing (no env mutation): the env spellings
    // attach_learning wires in.
    use primecortex_memory::lessons::LessonStoreMode;
    assert_eq!(lesson_store_mode_from_value(None), None);
    assert_eq!(lesson_store_mode_from_value(Some("")), None);
    assert_eq!(lesson_store_mode_from_value(Some("bogus")), None);
    assert_eq!(
        lesson_store_mode_from_value(Some("off")),
        Some(LessonStoreMode::Off)
    );
    assert_eq!(
        lesson_store_mode_from_value(Some("readonly")),
        Some(LessonStoreMode::ReadOnly)
    );
    assert_eq!(
        lesson_store_mode_from_value(Some("READWRITE")),
        Some(LessonStoreMode::ReadWrite)
    );
    // Costly p50: digits only, positive.
    assert_eq!(costly_p50_override_from_value(None), None);
    assert_eq!(costly_p50_override_from_value(Some("")), None);
    assert_eq!(costly_p50_override_from_value(Some("42")), Some(42));
    assert_eq!(costly_p50_override_from_value(Some(" 7 ")), Some(7));
    assert_eq!(costly_p50_override_from_value(Some("0")), None);
    assert_eq!(costly_p50_override_from_value(Some("-3")), None);
    assert_eq!(costly_p50_override_from_value(Some("+3")), None);
    assert_eq!(costly_p50_override_from_value(Some("3.5")), None);
    assert_eq!(costly_p50_override_from_value(Some("abc")), None);
}

#[test]
fn profile_resolution_precedence_and_unknown() {
    // Pure resolution: flag > env > smart; unknown = Err with list.
    assert_eq!(resolve_profile_from(None, None), Ok(HarnessProfile::Smart));
    assert_eq!(
        resolve_profile_from(None, Some("rich")),
        Ok(HarnessProfile::Rich)
    );
    assert_eq!(
        resolve_profile_from(None, Some("minimal")),
        Ok(HarnessProfile::Minimal)
    );
    assert_eq!(
        resolve_profile_from(None, Some("smart")),
        Ok(HarnessProfile::Smart)
    );
    assert_eq!(
        resolve_profile_from(Some("bash-only"), Some("minimal")),
        Ok(HarnessProfile::BashOnly),
        "flag wins over env"
    );
    let err = resolve_profile_from(Some("bogus"), None).expect_err("unknown must fail");
    assert!(err.contains("unsupported --profile"), "{err}");
    assert!(err.contains("rich, smart, minimal, bash-only"), "{err}");
    let err = resolve_profile_from(None, Some("nope")).expect_err("unknown env must fail");
    assert!(err.contains("unsupported"), "{err}");
}

#[test]
fn parse_flags_accepts_profile_forms() {
    let spaced = parse_flags(&[
        "--profile".to_owned(),
        "minimal".to_owned(),
        "hi".to_owned(),
    ])
    .expect("parse spaced");
    assert_eq!(spaced.agent.profile.as_deref(), Some("minimal"));

    let equals =
        parse_flags(&["--profile=bash-only".to_owned(), "hi".to_owned()]).expect("parse equals");
    assert_eq!(equals.agent.profile.as_deref(), Some("bash-only"));

    // Unknown VALUES parse (raw storage); validation is the
    // command's job (exit 2 / unsupported text), never a parser
    // bail or panic — this is the stable eval-facing contract.
    let bogus = parse_flags(&["--profile".to_owned(), "bogus".to_owned()])
        .expect("bogus value still parses");
    assert_eq!(bogus.agent.profile.as_deref(), Some("bogus"));
    assert!(resolve_profile_from(bogus.agent.profile.as_deref(), None).is_err());

    // flags_agent_config carries the resolved profile (env-free
    // here because the flag is explicit).
    let cfg = flags_agent_config(&Flags {
        agent: AgentFlags {
            profile: Some("minimal".to_owned()),
            ..Default::default()
        },
        ..Flags::default()
    });
    assert_eq!(cfg.profile, HarnessProfile::Minimal);
}

#[test]
fn cli_builders_set_default_budgets_and_output_cap() {
    // A10/D1 (T40-A): CLI-built agents carry the documented budget
    // defaults (2M turn / 10M session) and the T33 output cap —
    // never uncapped. Pure-field assertions on the builders.
    let cfg = flags_agent_config(&Flags::default());
    assert_eq!(
        cfg.budget.max_turn_tokens,
        Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS)
    );
    assert_eq!(
        cfg.budget.max_session_tokens,
        Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS)
    );
    assert_eq!(
        cfg.max_output_tokens,
        Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)
    );
    // The helper path (web/daemon/tui factories via `agent_config`)
    // carries the same budget defaults.
    let helper = agent_config(None);
    assert_eq!(
        helper.budget.max_turn_tokens,
        Some(primecortex_core::DEFAULT_MAX_TURN_TOKENS)
    );
    // Explicit caller caps survive the fill (only unset fields fill).
    let mut explicit = AgentConfig::default();
    explicit.budget.max_turn_tokens = Some(123);
    with_default_budgets(&mut explicit);
    assert_eq!(explicit.budget.max_turn_tokens, Some(123));
    assert_eq!(
        explicit.budget.max_session_tokens,
        Some(primecortex_core::DEFAULT_MAX_SESSION_TOKENS)
    );
}

#[test]
fn learning_precedence_and_config_key_pure() {
    // Config key parsing.
    assert_eq!(learning_from_config_text("learning = true\n"), Some(true));
    assert_eq!(learning_from_config_text("learning = false\n"), Some(false));
    assert_eq!(learning_from_config_text("other = 1\n"), None);
    assert_eq!(learning_from_config_text("learning = \"yes\"\n"), None);
    assert_eq!(learning_from_config_text("not toml [[["), None);
    // Precedence: flag > env-off > env-on > config > off.
    assert!(learning_enabled_from(true, false, true, Some(false)));
    assert!(!learning_enabled_from(false, true, true, Some(true)));
    assert!(learning_enabled_from(false, true, false, Some(false)));
    assert!(learning_enabled_from(false, false, false, Some(true)));
    assert!(!learning_enabled_from(false, false, false, Some(false)));
    assert!(!learning_enabled_from(false, false, false, None));
}

#[test]
fn max_output_tokens_precedence_flag_env_config_default() {
    // W5 T33 resolution: flag > env > config > core default;
    // 0/none/off on any layer = provider default (None).
    assert_eq!(max_output_tokens_from_value(Some("4096")), Some(Some(4096)));
    assert_eq!(max_output_tokens_from_value(Some("0")), Some(None));
    assert_eq!(max_output_tokens_from_value(Some("none")), Some(None));
    assert_eq!(max_output_tokens_from_value(Some("OFF")), Some(None));
    assert_eq!(max_output_tokens_from_value(Some("junk")), None);
    assert_eq!(max_output_tokens_from_value(None), None);
    assert_eq!(
        max_output_tokens_from_config_text("max_output_tokens = 8192\n"),
        Some(Some(8192))
    );
    assert_eq!(
        max_output_tokens_from_config_text("max_output_tokens = 0\n"),
        Some(None)
    );
    assert_eq!(max_output_tokens_from_config_text("other = 1\n"), None);
    // Precedence.
    assert_eq!(
        resolve_max_output_tokens(Some(1024), Some(Some(2048)), Some(Some(4096))),
        Some(1024)
    );
    assert_eq!(
        resolve_max_output_tokens(Some(0), Some(Some(2048)), None),
        None
    );
    assert_eq!(
        resolve_max_output_tokens(None, Some(None), Some(Some(4096))),
        None
    );
    assert_eq!(
        resolve_max_output_tokens(None, None, Some(Some(4096))),
        Some(4096)
    );
    assert_eq!(
        resolve_max_output_tokens(None, None, None),
        Some(primecortex_core::DEFAULT_MAX_OUTPUT_TOKENS)
    );
    // Flag parses in both forms.
    let flags =
        parse_flags(&["--max-output-tokens".to_owned(), "512".to_owned()]).expect("space form");
    assert_eq!(flags.agent.max_output_tokens, Some(512));
    let flags = parse_flags(&["--max-output-tokens=768".to_owned()]).expect("equals form");
    assert_eq!(flags.agent.max_output_tokens, Some(768));
}
