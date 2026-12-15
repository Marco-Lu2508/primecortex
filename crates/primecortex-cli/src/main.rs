//! `primecortex` binary: persistent daily-use CLI.
//!
//! Commands: `run`, `repl`/`chat`, `tui`, `sessions …`, `models`, `doctor`,
//! `voice status`, `memory …`, `skills …`, `schedule …`, plus the existing
//! `eval`/`bench`/`serve`/`acp`.
//!
//! Configuration via env (never flags, never logged):
//!   PRIMECORTEX_BASE_URL (default https://openrouter.ai/api/v1)
//!   PRIMECORTEX_API_KEY  (required for live mode)
//!   PRIMECORTEX_MODEL    (default anthropic/claude-sonnet-4)
//!   PRIMECORTEX_SIDE_MODEL (optional cheap model id for side-calls — reflection/profile/compaction; empty/unset = Reviewer/Compactor role routing unchanged)
//!   PRIMECORTEX_PROVIDER (default openrouter; override slug when using a custom endpoint)
//!   PRIMECORTEX_REASONING (default max)
//!   PRIMECORTEX_DATA_DIR (session/memory/skills/schedule storage root)
//!   PRIMECORTEX_TELEGRAM_BOT_TOKEN / _ALLOWED_CHAT_IDS / _API_BASE (`telegram` gateway only)
//!   PRIMECORTEX_TRIFECTA (off|confirm|block; lethal-trifecta egress policy, default confirm)
//!   PRIMECORTEX_VERIFY_FILTER=1 (opt-in fast verify: `verify:`-marked cargo test runs via shell.run become filtered --lib runs; see shell.run tool description)
//!   PRIMECORTEX_SHARED_CARGO_TARGET (opt-in: sets CARGO_TARGET_DIR for shell.run children to this path)
//!
//! Without an API key the binary uses the deterministic fake provider
//! so every command works offline in tests.

mod cli;
mod commands;

use cli::agent_build::*;
use commands::*;
use cli::flags::*;
use cli::provider::*;
use cli::usage::USAGE;
use primecortex_acp::AcpServer;
use primecortex_cli::tui::runtime::{TuiRuntime, tui_agent, tui_agent_without_approver};
use primecortex_cli::tui::state::Key as TuiKey;
use primecortex_cli::{
    MEMORY_DB_NAME, SCHEDULE_FILE_NAME, SESSION_DB_NAME, approve_all_approver, data_dir_from_env,
    deny_all_approver, ensure_dir, grep_sessions, open_job_registry, open_memory_store,
    open_session_store, parse_approval_answer, render_jsonl, render_markdown,
    render_transcript_json, resolve_data_dir, skills_dir, stdin_is_terminal, terminal_approver,
};
use primecortex_core::{Agent, AgentConfig, SessionSink, SessionStore, StoreSink};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_orchestrate::JobRegistry;
use primecortex_orchestrate::{ChildTask, Heartbeat, WaveConfig, run_wave_with};
use primecortex_provider::Provider;
use primecortex_provider::catalog::{PROVIDER_CATALOG, ProvidersConfig, find_provider, mask_key};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    HarnessProfile, LoadedMcp, Tool, ToolContext, ToolRegistry, VoiceSpeakTool, builtin_registry,
    load_mcp_into, mcp_config_path, profiled_registry, voice_status,
};
use primecortex_types::{
    ContentPart, MemoryEntry, MemoryKind, Message, PrimeCortexError, Role, Session, SessionId,
    SkillStatus,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Parsed `--pilot*` flags for `eval bench --pilot` (peeled in
/// [`cmd_eval_bench`], like the existing bench flags).
struct PilotCliOpts {
    tasks: usize,
    seeds: usize,
    budget_tokens: u64,
    out: PathBuf,
    /// `--pilot-keep` (pc24): run only the hidden tasks the
    /// screening report kept, instead of the `--pilot-tasks`
    /// round-robin selection.
    keep: bool,
    /// `--pilot-keep-report PATH`: screening report to read the
    /// keep list from. `None` = `./screen-report.json` in the cwd.
    keep_report: Option<PathBuf>,
    /// `--pilot-trace` (pc26): run only the contrast arms
    /// `off`/`frozen`/`trace` (trace-retrieval arm: one top-1
    /// verified-episode excerpt lesson per task family, collected
    /// in memory during the train phase) instead of the default
    /// `off`/`placebo`/`frozen` arms. Implies `--pilot`.
    trace: bool,
    /// `--pilot-oracle` (pc26): additionally run the `oracle` arm
    /// (one hand-written family lesson per task) next to the
    /// selected arms. Implies `--pilot`.
    oracle: bool,
}

/// Report path derived from the records path: `pilot-report.json`
/// next to `--pilot-out` (default: `./pilot-report.json`).
fn pilot_report_path_for(out: &Path) -> PathBuf {
    match out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("pilot-report.json"),
        _ => PathBuf::from("pilot-report.json"),
    }
}

/// Screening report `--pilot-keep` reads: the explicit
/// `--pilot-keep-report` path, else `./screen-report.json` in the
/// cwd (pc24 spec; note `--screen` writes its report next to
/// `--pilot-out`, so a non-default `--pilot-out` needs the
/// explicit flag to point at it).
fn pilot_keep_report_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from("screen-report.json"),
    }
}

/// Kept task ids from a parsed screening report (`ScreenReport`
/// JSON: `tasks[]` with string `id` and boolean `keep`), in
/// report order. Malformed shapes are honest errors naming the
/// offending entry — a keep list is never guessed.
fn pilot_keep_ids_from_report(value: &serde_json::Value) -> Result<Vec<String>, String> {
    let tasks = value["tasks"]
        .as_array()
        .ok_or_else(|| "missing `tasks` array".to_owned())?;
    let mut ids = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        let id = task["id"]
            .as_str()
            .ok_or_else(|| format!("tasks[{i}] has no string `id`"))?;
        let keep = task["keep"]
            .as_bool()
            .ok_or_else(|| format!("tasks[{i}] ({id}) has no boolean `keep`"))?;
        if keep {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

/// Enumerate every lesson in a train store. The memory API has no
/// "all lessons" getter (`lessons_for_scope` filters by scope glob),
/// so probe with every bank file path, every bank parent directory,
/// and root probes for every bank extension (plus common ones):
/// agent-written lesson scopes are `""`, `*.ext`, or `<dir>/**`
/// from touched paths, all of which these probes cover for bank
/// tasks. The caller verifies completeness by comparing
/// [`primecortex_memory::lessons::lesson_store_snapshot_hash`] of
/// the result against the store's own snapshot hash.
fn pilot_all_lessons(store: &primecortex_memory::MemoryStore) -> Vec<primecortex_memory::Lesson> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut probes: BTreeSet<String> = BTreeSet::new();
    let mut exts: BTreeSet<String> = [
        "rs", "txt", "md", "toml", "json", "sql", "yaml", "yml", "py", "sh", "csv",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    for task in primecortex_eval::builtin_taskbank() {
        for file in primecortex_eval::seed_files(&task)
            .into_iter()
            .chain(primecortex_eval::solution_files(&task))
            .chain(primecortex_eval::naive_files(&task))
        {
            probes.insert(file.path.clone());
            if let Some((_, ext)) = file.path.rsplit_once('.')
                && !ext.is_empty()
                && !ext.contains('/')
            {
                exts.insert(ext.to_owned());
            }
            let segs: Vec<&str> = file.path.split('/').collect();
            for i in 1..segs.len() {
                let dir = segs[..i].join("/");
                probes.insert(format!("{dir}/pilot-probe.rs"));
                probes.insert(format!("{dir}/pilot-probe.txt"));
                probes.insert(format!("{dir}/pilot-probe"));
            }
        }
    }
    for ext in &exts {
        probes.insert(format!("pilot-probe.{ext}"));
    }
    probes.insert("pilot-probe".to_owned());
    let mut by_id: BTreeMap<String, primecortex_memory::Lesson> = BTreeMap::new();
    for probe in &probes {
        if let Ok(lessons) = store.lessons_for_scope(probe) {
            for lesson in lessons {
                by_id.entry(lesson.id.clone()).or_insert(lesson);
            }
        }
    }
    by_id.into_values().collect()
}

/// `primecortex eval bench --pilot` — live paired learning-proof
/// entry (pc20; `docs/PROOF-DESIGN.md` pilot, pc19 runner).
///
/// Train phase: for every selected test-task family, all train-split
/// bank instances run once through the agent (same provider as the
/// test phase) in ReadWrite mode against a per-family train store;
/// the lessons those runs wrote are then frozen (snapshot hash
/// logged). Every train workspace is scored with the bank scorer
/// before deletion, and episodes / verified (scorer pass) /
/// agent_verified (clean finish with executed tools) /
/// lessons_written are reported separately, total and per family
/// (`train_episodes`/`train_verified`/`train_agent_verified`/
/// `train_lessons_written`/`train_families`), so a family with 0
/// lessons reads as what it is instead of an opaque zero. A family
/// outside the test selection is trained the same way to supply
/// the placebo arm's foreign lessons (honest placeholder when that
/// yields none, or no foreign family exists).
/// Test phase: [`primecortex_eval::suite::run_pilot_paired_budgeted`]
/// with arms off/placebo/frozen, fresh data dir + workspace per
/// `(arm, task, seed)` inside the runner.
///
/// Budget: `--pilot-budget-tokens` is a hard cap on the summed
/// provider-reported prompt+completion tokens over train + test;
/// checked after every train run and every test run. Exceeding it
/// stops the pilot, writes records-so-far plus the report with
/// `budget_exceeded: true`, and exits 2. `0` = unlimited, with a
/// warning. Exit 0 only when the report was written without a
/// budget abort.
///
/// `--pilot-keep [--pilot-keep-report PATH]` (pc24): instead of
/// the `--pilot-tasks` round-robin, run exactly the hidden tasks
/// the screening report kept (default `./screen-report.json`).
/// The keep list is resolved before any provider is built; a
/// missing/malformed report (or one keeping 0 tasks) is an
/// honest error exit before anything runs. Placebo lessons are
/// seeded forced + token-matched to the frozen pool (pc24), so
/// the placebo arm really injects foreign lessons.
///
/// `--pilot-trace [--pilot-oracle]` (pc26, Opus R5 #1 trace-
/// retrieval contrast): the test phase runs only
/// `off`/`frozen`/`trace` (+ `oracle` with `--pilot-oracle`) on
/// the same seeds — Distilled vs Trace-Excerpt vs Oracle through
/// the same injection pipeline. During the train phase the CLI
/// additionally keeps, in memory only, each episode's turn
/// history excerpt (action/command lines of the best verified —
/// scorer-passed, fewest steps — train episode per selected
/// family, ≤600 chars; no new schema, no persisted traces) and
/// seeds exactly that one excerpt lesson per test task. A family
/// without a verified train episode gets the honest empty trace
/// arm (record/report notes say so). The foreign placebo train
/// family is skipped in trace mode (the placebo arm does not
/// run, so its budget is not spent); budget-cap logic is
/// otherwise unchanged. Pilot seeding caps frozen/placebo lessons
/// at 2 per scope (suite guardrail `k <= 2`).
///
/// Stall/keepalive/verify/shared-target (PROOF-DESIGN §6): stall
/// shadow is enforced through the existing env wiring
/// (`PRIMECORTEX_STALL_MODE=shadow` is set in this process before
/// any agent is built, so `Agent::new` picks shadow mode). The
/// keepalive/verify-filter/shared-target switches are NOT unset in
/// the subprocess env by the pilot; their env bits at pilot start
/// are recorded as report notes (keepalive/verify ride in every
/// record's `config_hash`; shared-target does not, so that bit is
/// note-only and a set shared target invalidates isolation).
#[allow(clippy::too_many_lines)]
async fn cmd_eval_bench_pilot(
    flags: Flags,
    profile_name: &str,
    json: bool,
    pilot: PilotCliOpts,
) -> anyhow::Result<()> {
    use primecortex_eval::suite::{
        PilotArm, PilotOpts, TraceLessonsByFamily, run_pilot_paired_budgeted_with_trace,
    };
    use primecortex_memory::lessons::{LessonStoreMode, lesson_store_snapshot_hash};
    use std::time::{SystemTime, UNIX_EPOCH};

    // --pilot-keep (pc24): resolve the screening keep list FIRST,
    // before any provider is built or run starts, so a missing or
    // malformed report fails honestly and cheaply instead of
    // after a train phase. Default path: ./screen-report.json.
    let mut keep_ids: Vec<String> = Vec::new();
    let mut keep_report_used: Option<PathBuf> = None;
    if pilot.keep {
        let path = pilot_keep_report_path(pilot.keep_report.as_deref());
        if !path.exists() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: screening report not found at {} — run \
                 `eval bench --pilot --screen` first (it writes \
                 screen-report.json next to --pilot-out) or pass \
                 --pilot-keep-report PATH",
                path.display()
            ));
        }
        let text = std::fs::read_to_string(&path).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: cannot read screening report {}: {e}",
                path.display()
            )
        })?;
        let value: serde_json::Value = serde_json::from_str(&text).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: screening report {} is not valid JSON: {e}",
                path.display()
            )
        })?;
        keep_ids = pilot_keep_ids_from_report(&value).map_err(|e| {
            anyhow::anyhow!(
                "--pilot-keep: invalid screening report {}: {e}",
                path.display()
            )
        })?;
        if keep_ids.is_empty() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: screening report {} keeps 0 tasks — nothing \
                 to run (re-run --screen; kept tasks need off <= 2/3 and \
                 a full oracle pass)",
                path.display()
            ));
        }
        keep_report_used = Some(path);
    }

    // Stall shadow first (existing env wiring, see fn docs).
    let stall_env_before = std::env::var("PRIMECORTEX_STALL_MODE").ok();
    // SAFETY: this runs at pilot-command start, before any agent or
    // worker thread is spawned in this dedicated process; no other
    // thread reads the environment concurrently with this write.
    unsafe {
        std::env::set_var("PRIMECORTEX_STALL_MODE", "shadow");
    }

    let mut notes: Vec<String> = vec![format!(
        "pilot: stall shadow enforced via PRIMECORTEX_STALL_MODE=shadow \
         (env before pilot: {})",
        stall_env_before.as_deref().unwrap_or("<unset>")
    )];
    if pilot.budget_tokens == 0 {
        eprintln!(
            "warning: eval bench --pilot runs with --pilot-budget-tokens=0 (unlimited): \
             no hard token cap — a live pilot can spend unbounded tokens"
        );
        notes.push(
            "budget: --pilot-budget-tokens=0 (unlimited, no hard cap) — WARNING: \
             no budget protection on this pilot run"
                .to_owned(),
        );
    }
    let keepalive_env = std::env::var("PRIMECORTEX_CACHE_KEEPALIVE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let verify_env = std::env::var("PRIMECORTEX_VERIFY_FILTER")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    let shared_env = env_nonempty("PRIMECORTEX_SHARED_CARGO_TARGET")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    notes.push(format!(
        "pilot config env notes: keepalive_enabled_env={keepalive_env} \
         verify_filter_enabled_env={verify_env} shared_cargo_target_env={shared_env}; \
         pilot does NOT unset these env switches — keepalive/verify bits ride in \
         every record's config_hash, shared-target does not (note-only; a set \
         shared target breaks per-run target isolation)"
    ));

    // Provider: --fake stays fake; otherwise the existing
    // pick_provider path builds the live provider for the flags role.
    let provider: Arc<dyn Provider> = if flags.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();
    let model_label = provider.default_model().to_owned();
    notes.push(format!(
        "pilot provider: slug={provider_label} model={model_label} fake={}",
        flags.fake
    ));

    let mut cfg = flags_agent_config(&flags);
    if let Some(parsed) = primecortex_tools::HarnessProfile::parse(profile_name) {
        cfg.profile = parsed;
    }
    cfg.checkpoints = false;
    let tools = registry();

    // Test-task selection: round-robin over families (first test
    // instance per family first), deterministic in bank order —
    // or, with --pilot-keep (pc24), exactly the hidden variants
    // the screening report kept (report order; ids that resolve
    // to no hidden test task are noted and skipped, and
    // `--pilot-tasks` is ignored in keep mode).
    let bank = primecortex_eval::builtin_taskbank();
    let mut test_bank: Vec<primecortex_eval::TaskBankTask> = Vec::new();
    if pilot.keep {
        notes.push(format!(
            "pilot-keep: {} kept task id(s) from {}; --pilot-tasks={} \
             ignored in keep mode (the screening report is authoritative)",
            keep_ids.len(),
            keep_report_used
                .as_ref()
                .map_or("<none>".to_owned(), |p| p.display().to_string()),
            pilot.tasks
        ));
        let mut unknown: Vec<String> = Vec::new();
        for id in &keep_ids {
            let found = bank
                .iter()
                .filter(|t| t.split == primecortex_eval::TaskSplit::Test)
                .find_map(|t| {
                    let hidden = t.hidden_variant();
                    (hidden.id == *id).then_some(hidden)
                });
            match found {
                Some(task) => test_bank.push(task),
                None => unknown.push(id.clone()),
            }
        }
        if !unknown.is_empty() {
            notes.push(format!(
                "pilot-keep: {} report id(s) resolve to no hidden test \
                 task, skipped: {}",
                unknown.len(),
                unknown.join(",")
            ));
        }
        if test_bank.is_empty() {
            return Err(anyhow::anyhow!(
                "--pilot-keep: none of the {} kept id(s) in {} resolve to \
                 hidden test tasks — nothing to run",
                keep_ids.len(),
                keep_report_used
                    .as_ref()
                    .map_or("<none>".to_owned(), |p| p.display().to_string())
            ));
        }
    } else {
        let mut round = 0usize;
        while test_bank.len() < pilot.tasks {
            let mut progressed = false;
            for family in primecortex_eval::TaskFamily::all() {
                let fam_tests: Vec<&primecortex_eval::TaskBankTask> = bank
                    .iter()
                    .filter(|t| t.family == family && t.split == primecortex_eval::TaskSplit::Test)
                    .collect();
                if let Some(task) = fam_tests.get(round)
                    && test_bank.len() < pilot.tasks
                {
                    test_bank.push((*task).clone());
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
            round += 1;
        }
        if test_bank.len() < pilot.tasks {
            notes.push(format!(
                "pilot: requested {} test tasks, bank test split provides only {} (capped)",
                pilot.tasks,
                test_bank.len()
            ));
        }
    }
    let mut selected_families: Vec<primecortex_eval::TaskFamily> = Vec::new();
    for task in &test_bank {
        if !selected_families.contains(&task.family) {
            selected_families.push(task.family);
        }
    }
    // One foreign family trains purely for the placebo arm.
    // pc26: in trace mode the placebo arm does not run, so the
    // foreign train family is skipped entirely (its tokens would
    // be spent for nothing; the budget cap logic itself is
    // unchanged). The placebo notes below disclose the skip.
    let placebo_family = if pilot.trace {
        None
    } else {
        primecortex_eval::TaskFamily::all()
            .into_iter()
            .find(|f| !selected_families.contains(f))
    };
    let mut train_families = selected_families.clone();
    if let Some(family) = placebo_family {
        train_families.push(family);
    }

    // ---- Train phase (ReadWrite, per-family store, frozen after) ----
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let train_root = std::env::temp_dir().join(format!(
        "pc-eval-pilot-train-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&train_root)?;

    let mut budget_used: u64 = 0;
    let mut budget_exceeded = false;
    let mut train_runs = 0usize;
    // Report honesty (pc25): episodes / verified / lessons written
    // are counted separately (total + per family) so a `lessons=0`
    // family is readable: `verified` = bank-scorer pass on the
    // post-turn workspace, `agent_verified` = clean finish with
    // executed tools (the core verified-success shape), lessons =
    // enumerated store rows at freeze time.
    let mut train_verified = 0usize;
    let mut train_agent_verified = 0usize;
    let mut train_lessons_written = 0usize;
    let mut train_family_reports: Vec<serde_json::Value> = Vec::new();
    let mut frozen_lessons: Vec<primecortex_memory::Lesson> = Vec::new();
    let mut placebo_lessons: Vec<primecortex_memory::Lesson> = Vec::new();
    // pc26 trace arm: in-memory excerpt candidates per episode
    // (selected families only are consumed below). Deliberately
    // process-local: the train histories already exist here, so
    // no SessionStore schema is read or added and nothing about
    // episode traces is persisted beyond this pilot run.
    let mut trace_candidates: Vec<primecortex_eval::suite::TrainEpisodeExcerpt> = Vec::new();

    for family in &train_families {
        let fam_dir = train_root.join(family.as_str());
        std::fs::create_dir_all(&fam_dir)?;
        let memory = primecortex_memory::MemoryStore::open(fam_dir.join("memory.db"))
            .map_err(|e| anyhow::anyhow!("pilot train[{family:?}]: open memory store: {e}"))?;
        let memory_store = Arc::new(std::sync::Mutex::new(memory));
        let session_store = Arc::new(
            SessionStore::open(fam_dir.join("sessions.db"))
                .map_err(|e| anyhow::anyhow!("pilot train[{family:?}]: open session store: {e}"))?,
        );
        let train_instances: Vec<primecortex_eval::TaskBankTask> = bank
            .iter()
            .filter(|t| t.family == *family && t.split == primecortex_eval::TaskSplit::Train)
            .cloned()
            .collect();
        let mut fam_episodes = 0usize;
        let mut fam_verified = 0usize;
        let mut fam_agent_verified = 0usize;
        for task in &train_instances {
            let root = fam_dir.join(format!("ws-{}", task.id));
            primecortex_eval::build_seed_workspace(task, &root)
                .map_err(|e| anyhow::anyhow!("pilot train: seed {}: {e}", task.id))?;
            let session_id = format!("pilot-train-{}-{}", family.as_str(), task.id);
            let recorder = Arc::new(primecortex_eval::TraceRecorder::new(
                session_id.clone(),
                0,
                provider.default_model().to_owned(),
            ));
            let mut train_cfg = cfg.clone();
            train_cfg.checkpoints = false;
            train_cfg.lesson_store_mode = LessonStoreMode::ReadWrite;
            train_cfg.profile_store = Some(Arc::clone(&memory_store));
            train_cfg.reflections = Some(Arc::clone(&session_store));
            let agent = Agent::new(Arc::clone(&provider), Arc::clone(&tools), train_cfg)
                .with_observer(recorder.clone());
            let ctx = ToolContext {
                cwd: root.to_string_lossy().into_owned(),
                session_id: session_id.clone(),
            };
            let mut history: Vec<Message> = Vec::new();
            let outcome = agent
                .run_turn(&mut history, task.prompt.clone(), &ctx)
                .await;
            // Report honesty (pc25): score the post-turn workspace
            // BEFORE it is deleted below. A cheap clean episode can
            // be verified on both axes yet write no lesson (the pc12
            // costly gate needs a costly signal) — the split counts
            // make a `lessons=0` family readable instead of opaque.
            let verdict = primecortex_eval::score_task(task, &root);
            if verdict.passed {
                fam_verified += 1;
            }
            if outcome
                .as_ref()
                .is_ok_and(|o| o.finished_cleanly && !o.tools_run.is_empty())
            {
                fam_agent_verified += 1;
            }
            let traces = recorder.finish();
            // pc26 trace arm: harvest this episode's action/command
            // excerpt NOW, while history + workspace root are alive
            // (the workspace is deleted below; the excerpt itself is
            // kept in memory only). `verified` for the trace arm is
            // the bank-scorer pass above; steps = trace records,
            // falling back to executed tool calls when none exist.
            if pilot.trace {
                let episode_excerpt = primecortex_eval::suite::episode_excerpt(&history, &root);
                let episode_steps = if traces.is_empty() {
                    outcome.as_ref().map_or(0, |o| o.tools_run.len())
                } else {
                    traces.len()
                };
                trace_candidates.push(primecortex_eval::suite::TrainEpisodeExcerpt {
                    family: family.as_str().to_owned(),
                    task_id: task.id.clone(),
                    source_session: session_id.clone(),
                    steps: episode_steps,
                    passed: verdict.passed,
                    excerpt: episode_excerpt.text,
                    scope_glob: episode_excerpt.scope_glob,
                });
            }
            let used: u64 = traces.iter().fold(0u64, |acc, t| {
                acc.saturating_add(t.input_tokens.unwrap_or(0))
                    .saturating_add(t.output_tokens.unwrap_or(0))
            });
            budget_used = budget_used.saturating_add(used);
            train_runs += 1;
            fam_episodes += 1;
            let _ = std::fs::remove_dir_all(&root);
            if pilot.budget_tokens > 0 && budget_used > pilot.budget_tokens {
                budget_exceeded = true;
                notes.push(format!(
                    "budget_exceeded during train phase: cumulative prompt+completion \
                     tokens {budget_used} exceeded cap {} after train run {train_runs} \
                     ({}); pilot stopped before the test phase",
                    pilot.budget_tokens, task.id
                ));
                break;
            }
        }
        // Freeze this family's store (partial when the budget broke
        // mid-family: lessons written so far, hash says so honestly).
        let (fam_lessons, fam_hash, fam_complete) = {
            let guard = memory_store
                .lock()
                .map_err(|_| anyhow::anyhow!("pilot train store lock poisoned"))?;
            let lessons = pilot_all_lessons(&guard);
            let store_hash = guard
                .lesson_store_snapshot_hash()
                .map_err(|e| anyhow::anyhow!("pilot train: snapshot hash: {e}"))?;
            let complete = lesson_store_snapshot_hash(&lessons) == store_hash;
            (lessons, store_hash, complete)
        };
        notes.push(format!(
            "train[{}]: instances={} episodes={fam_episodes} verified={fam_verified} \
             agent_verified={fam_agent_verified} lessons={} snapshot_hash={} \
             enumeration_complete={fam_complete}",
            family.as_str(),
            train_instances.len(),
            fam_lessons.len(),
            fam_hash
        ));
        train_verified += fam_verified;
        train_agent_verified += fam_agent_verified;
        train_lessons_written += fam_lessons.len();
        train_family_reports.push(serde_json::json!({
            "family": family.as_str(),
            "instances": train_instances.len(),
            "episodes": fam_episodes,
            "verified": fam_verified,
            "agent_verified": fam_agent_verified,
            "lessons_written": fam_lessons.len(),
            "snapshot_hash": fam_hash,
            "enumeration_complete": fam_complete,
        }));
        if !fam_complete {
            notes.push(format!(
                "train[{}]: WARNING scope-probe enumeration did not reproduce the \
                 store snapshot hash; the frozen lesson set may be incomplete",
                family.as_str()
            ));
        }
        if selected_families.contains(family) {
            frozen_lessons.extend(fam_lessons);
        } else {
            placebo_lessons = fam_lessons;
        }
        if budget_exceeded {
            break;
        }
    }
    // ---- pc26 trace excerpts: top-1 verified episode per family ----
    // Selected (test) families only; the foreign placebo family
    // never contributes a trace lesson. A family whose train phase
    // produced no scorer-passed episode (or only empty excerpts)
    // seeds nothing — the trace arm then runs honestly empty for
    // its tasks and the per-family note below says so.
    let mut trace_lessons_by_family = TraceLessonsByFamily::new();
    let mut trace_family_reports: Vec<serde_json::Value> = Vec::new();
    for family in &selected_families {
        let fam_candidates: Vec<primecortex_eval::suite::TrainEpisodeExcerpt> = trace_candidates
            .iter()
            .filter(|c| c.family == family.as_str())
            .cloned()
            .collect();
        let verified_episodes = fam_candidates.iter().filter(|c| c.passed).count();
        let best = primecortex_eval::suite::best_verified_train_excerpt(&fam_candidates);
        let (seeded, best_task, best_steps, excerpt_chars, excerpt_scope) = match &best {
            Some(episode) => {
                match primecortex_eval::suite::trace_lesson_from_train_excerpt(episode) {
                    Some(lesson) => {
                        let chars = lesson.text.chars().count();
                        let scope = lesson.scope_glob.clone();
                        trace_lessons_by_family.insert(family.as_str().to_owned(), lesson);
                        (
                            true,
                            Some(episode.task_id.clone()),
                            Some(episode.steps),
                            chars,
                            scope,
                        )
                    }
                    None => (
                        false,
                        Some(episode.task_id.clone()),
                        Some(episode.steps),
                        0,
                        episode.scope_glob.clone(),
                    ),
                }
            }
            None => (false, None, None, 0, String::new()),
        };
        trace_family_reports.push(serde_json::json!({
            "family": family.as_str(),
            "episodes": fam_candidates.len(),
            "verified_episodes": verified_episodes,
            "seeded": seeded,
            "best_task": best_task,
            "best_steps": best_steps,
            "excerpt_chars": excerpt_chars,
            "scope_glob": excerpt_scope,
        }));
        notes.push(format!(
            "trace[{}]: episodes={} verified={verified_episodes} seeded={seeded} \
             best_task={} best_steps={} excerpt_chars={excerpt_chars} \
             scope={excerpt_scope:?} (top-1 verified episode excerpt, \
             in-memory only — no persisted traces)",
            family.as_str(),
            fam_candidates.len(),
            best_task.as_deref().unwrap_or("<none>"),
            best_steps.map_or_else(|| "<none>".to_owned(), |s| s.to_string())
        ));
    }
    if pilot.trace {
        notes.push(format!(
            "trace arm (pc26): {} excerpt lesson(s) for selected familie(s) [{}]; \
             exactly 1 seeded per test task of that family (read-only, \
             force=false, task_start, train scope); pilot seeding caps \
             frozen/placebo at {} per scope (k<=2 guardrail); trace lessons \
             are probation lessons — injection follows the agent probation \
             gate (~half of sessions), the records' included counts are \
             the evidence",
            trace_lessons_by_family.len(),
            trace_lessons_by_family
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(","),
            primecortex_eval::suite::PILOT_SEED_PER_SCOPE_CAP
        ));
    }

    // pc24: the placebo arm seeds forced + token-matched lessons
    // (the runner re-applies the same matching at seeding time;
    // applying it here too keeps the CLI report counts/chars the
    // matched ones). Source family selection is unchanged: the
    // first family outside the test selection, trained above.
    let placebo_raw_chars: usize = placebo_lessons.iter().map(|l| l.text.chars().count()).sum();
    let frozen_chars: usize = frozen_lessons.iter().map(|l| l.text.chars().count()).sum();
    placebo_lessons =
        primecortex_eval::suite::token_matched_placebo_lessons(&placebo_lessons, &frozen_lessons);
    let placebo_matched_chars: usize = placebo_lessons.iter().map(|l| l.text.chars().count()).sum();
    notes.push(format!(
        "placebo force (pc24): token-matched {} foreign lesson(s) from {:?} \
         to the frozen pool (placebo_chars {placebo_raw_chars} -> \
         {placebo_matched_chars}, frozen_chars {frozen_chars}, \
         frozen_lessons {}); seeded with force=true — scope+probation \
         gates bypassed, budget/stale/trigger still apply",
        placebo_lessons.len(),
        placebo_family,
        frozen_lessons.len()
    ));
    let train_tokens_used = budget_used;
    let train_snapshot_hash = lesson_store_snapshot_hash(&frozen_lessons);
    notes.push(format!(
        "train frozen (pooled over selected families {}): frozen_lessons={} \
         placebo_lessons={} placebo_source_family={} train_snapshot_hash={}",
        selected_families
            .iter()
            .map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join(","),
        frozen_lessons.len(),
        placebo_lessons.len(),
        placebo_family.map_or("<none>".to_owned(), |f| f.as_str().to_owned()),
        train_snapshot_hash
    ));
    if pilot.trace {
        notes.push(
            "placebo: skipped in --pilot-trace mode (placebo arm not run; \
             no foreign train family trained)"
                .to_owned(),
        );
    } else if placebo_family.is_none() {
        notes.push(
            "placebo: no foreign family available in the bank (every family is a \
             test family) — placebo arm is the honest placeholder"
                .to_owned(),
        );
    } else if let Some(family) = placebo_family
        && placebo_lessons.is_empty()
    {
        notes.push(format!(
            "placebo: source family {} train phase wrote 0 lessons — placebo arm \
             is the honest placeholder (byte-identical to off, flagged in report)",
            family.as_str()
        ));
    }
    notes.push(
        "placebo limitation: run_pilot_paired takes one pooled placebo_lessons \
         set (not per-task rotated); the source above is foreign to every \
         selected test task. Since pc24 those lessons are seeded force=true \
         + token-matched to the frozen pool: the scope and probation gates \
         are bypassed, but budget, the stale-scope check and the trigger \
         filter still decide injection — a foreign lesson whose literal \
         scope directory is absent in a test workspace stays stale-blocked \
         (visible in the force-placebo eligible/included numbers)"
            .to_owned(),
    );

    // ---- Test phase (paired, budget-checked after every run) ----
    // pc26 arm selection: --pilot-trace runs ONLY off+frozen+trace
    // (+oracle with --pilot-oracle) on the same seeds; --pilot-oracle
    // alone adds oracle to the default three arms; otherwise the
    // default off/placebo/frozen set is unchanged.
    let pilot_arms: Vec<PilotArm> = if pilot.trace {
        let mut arms = vec![PilotArm::Off, PilotArm::Frozen, PilotArm::Trace];
        if pilot.oracle {
            arms.push(PilotArm::Oracle);
        }
        arms
    } else if pilot.oracle {
        vec![
            PilotArm::Off,
            PilotArm::Placebo,
            PilotArm::Frozen,
            PilotArm::Oracle,
        ]
    } else {
        PilotArm::all().to_vec()
    };
    let suite_tasks: Vec<primecortex_eval::SuiteTask> =
        test_bank.iter().map(|t| t.to_suite_task()).collect();
    let seeds_vec: Vec<u64> = (1..=u64::try_from(pilot.seeds).unwrap_or(0)).collect();
    let mut pilot_report: Option<primecortex_eval::suite::PilotReport> = None;
    if !budget_exceeded {
        let factory_provider = Arc::clone(&provider);
        let make_provider =
            move |_task: &primecortex_eval::SuiteTask, _arm: PilotArm, _seed: u64| {
                Arc::clone(&factory_provider)
            };
        let opts = PilotOpts {
            arms: pilot_arms.clone(),
            seeds: seeds_vec.clone(),
            order_seed: 42,
            bootstrap_resamples: 1000,
            bootstrap_seed: 42,
            provider_label: provider_label.clone(),
            frozen_lessons: frozen_lessons.clone(),
            placebo_lessons: placebo_lessons.clone(),
        };
        let (report, outcome) = run_pilot_paired_budgeted_with_trace(
            &suite_tasks,
            &opts,
            &trace_lessons_by_family,
            Arc::clone(&tools),
            cfg.clone(),
            make_provider,
            pilot.budget_tokens,
            budget_used,
        )
        .await;
        budget_used = outcome.budget_used;
        budget_exceeded = outcome.budget_exceeded;
        pilot_report = Some(report);
    }

    // ---- Report + records (always written, also on budget abort) ----
    let (records_json, deltas_list, leading_list, base_notes, placebo_placeholder) =
        match &pilot_report {
            Some(report) => {
                let value = report.to_json();
                (
                    value["records"].clone(),
                    value["deltas"].clone(),
                    value["leading_indicators"].clone(),
                    report.notes.clone(),
                    report.placebo_placeholder,
                )
            }
            None => (
                serde_json::json!([]),
                serde_json::json!([]),
                serde_json::json!([]),
                Vec::new(),
                placebo_lessons.is_empty(),
            ),
        };
    if let Some(report) = &pilot_report
        && report
            .records
            .iter()
            .any(|r| r.prompt_tokens.is_none() || r.completion_tokens.is_none())
    {
        notes.push(
            "budget accounting: some records reported no prompt/completion tokens \
             (None counts as 0) — a provider that reports no tokens cannot be \
             budget-capped"
                .to_owned(),
        );
    }
    notes.extend(base_notes);
    let delta_for = |arm: &str| -> serde_json::Value {
        deltas_list
            .as_array()
            .and_then(|arr| arr.iter().find(|d| d["arm"] == arm).cloned())
            .unwrap_or(serde_json::Value::Null)
    };
    let leading_for = |arm: &str| -> serde_json::Value {
        leading_list
            .as_array()
            .and_then(|arr| arr.iter().find(|l| l["arm"] == arm).cloned())
            .unwrap_or(serde_json::Value::Null)
    };
    let records_count = records_json.as_array().map_or(0, Vec::len);
    let report_json = serde_json::json!({
        "rig": "pilot-paired-v1",
        "provider_mode": provider_label,
        "model": model_label,
        "profile": profile_name,
        "tasks": test_bank.iter().map(|t| t.id.clone()).collect::<Vec<_>>(),
        "task_count": test_bank.len(),
        "requested_tasks": pilot.tasks,
        "seeds": seeds_vec,
        "seed_count": pilot.seeds,
        "arms": pilot_arms.iter().map(|a| a.as_str()).collect::<Vec<_>>(),
        "records_count": records_count,
        "records": records_json.clone(),
        "deltas": {
            "frozen_minus_off": delta_for("frozen"),
            "placebo_minus_off": delta_for("placebo"),
            "trace_minus_off": delta_for("trace"),
            "oracle_minus_off": delta_for("oracle"),
        },
        "paired_deltas": deltas_list,
        "leading_indicator": {
            "off": leading_for("off"),
            "placebo": leading_for("placebo"),
            "frozen": leading_for("frozen"),
            "trace": leading_for("trace"),
            "oracle": leading_for("oracle"),
        },
        "leading_indicators": leading_list,
        "budget_tokens_limit": pilot.budget_tokens,
        "budget_used": budget_used,
        "budget_exceeded": budget_exceeded,
        "abort_reason": budget_exceeded.then_some("budget_exceeded"),
        "train_runs": train_runs,
        "train_episodes": train_runs,
        "train_verified": train_verified,
        "train_agent_verified": train_agent_verified,
        "train_lessons_written": train_lessons_written,
        "train_families": train_family_reports,
        "train_tokens_used": train_tokens_used,
        "train_snapshot_hash": train_snapshot_hash,
        "frozen_lessons": frozen_lessons.len(),
        "placebo_lessons": placebo_lessons.len(),
        "placebo_source_family": placebo_family.map(|f| f.as_str()),
        "placebo_placeholder": placebo_placeholder,
        "pilot_keep": pilot.keep,
        "pilot_trace": pilot.trace,
        "pilot_oracle": pilot.oracle,
        "trace_lessons_seeded": if pilot.trace {
            trace_lessons_by_family.len()
        } else {
            0
        },
        "trace_excerpt_families": if pilot.trace {
            trace_lessons_by_family.keys().cloned().collect::<Vec<_>>()
        } else {
            Vec::new()
        },
        "trace_families": trace_family_reports,
        "keep_report": keep_report_used
            .as_ref()
            .map(|p| p.display().to_string()),
        "keep_tasks": keep_ids,
        "notes": notes,
    });

    let report_path = pilot_report_path_for(&pilot.out);
    if let Some(parent) = pilot.out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    if let Some(parent) = report_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut lines = String::new();
    if let Some(arr) = records_json.as_array() {
        for record in arr {
            lines.push_str(&serde_json::to_string(record)?);
            lines.push('\n');
        }
    }
    std::fs::write(&pilot.out, &lines)?;
    std::fs::write(
        &report_path,
        format!("{}\n", serde_json::to_string_pretty(&report_json)?),
    )?;
    let _ = std::fs::remove_dir_all(&train_root);

    if json {
        println!("{}", serde_json::to_string_pretty(&report_json)?);
    } else {
        println!(
            "eval bench --pilot: tasks={} seeds={} arms={} ({}) records={records_count} \
             budget_used={budget_used} budget_exceeded={budget_exceeded}",
            test_bank.len(),
            pilot.seeds,
            pilot_arms.len(),
            pilot_arms
                .iter()
                .map(|a| a.as_str())
                .collect::<Vec<_>>()
                .join(",")
        );
        println!("records: {}", pilot.out.display());
        println!("report: {}", report_path.display());
    }
    if budget_exceeded {
        eprintln!(
            "budget_exceeded: pilot stopped at {budget_used} tokens \
             (cap {}); records-so-far and report written to {}",
            pilot.budget_tokens,
            report_path.display()
        );
        std::process::exit(2);
    }
    Ok(())
}

/// `primecortex eval bench --pilot --screen` — Phase-1 screening
/// entry (pc23; Opus R4 Q2/Q5): instead of the paired pilot (no
/// train phase), screen the hidden-checker variants of the test
/// split with [`primecortex_eval::suite::screen_tasks`] (off x3 +
/// oracle x2 per task; oracle = the family's hand-written lesson
/// through the frozen injection pipeline) and print the
/// ScreenReport as JSON to stdout. The same JSON is written to
/// `screen-report.json` next to `--pilot-out`; its path is noted
/// on stderr so stdout stays parseable JSON. `--fake` stays fake;
/// otherwise the real provider is picked exactly like the pilot
/// path. The screening runner has no budget cap, so a set
/// `--pilot-budget-tokens` is warned about and ignored here.
async fn cmd_eval_bench_screen(
    flags: Flags,
    profile_name: &str,
    pilot: PilotCliOpts,
) -> anyhow::Result<()> {
    use primecortex_eval::suite::{PilotArm, ScreenOpts, screen_tasks};

    // Stall shadow first, same enforcement as the pilot path.
    let stall_env_before = std::env::var("PRIMECORTEX_STALL_MODE").ok();
    // SAFETY: same rationale as `cmd_eval_bench_pilot` — this runs
    // at screen-command start, before any agent or worker thread
    // is spawned in this dedicated process.
    unsafe {
        std::env::set_var("PRIMECORTEX_STALL_MODE", "shadow");
    }
    eprintln!(
        "screen: stall shadow enforced via PRIMECORTEX_STALL_MODE=shadow \
         (env before screen: {})",
        stall_env_before.as_deref().unwrap_or("<unset>")
    );
    if pilot.budget_tokens > 0 {
        eprintln!(
            "warning: --screen ignores --pilot-budget-tokens={} \
             (screening runner has no budget cap)",
            pilot.budget_tokens
        );
    }
    if pilot.trace || pilot.oracle {
        eprintln!(
            "warning: --screen ignores --pilot-trace/--pilot-oracle (screening \
             always runs off + oracle-via-frozen; trace excerpts need a \
             train phase)"
        );
    }

    // Provider: --fake stays fake; otherwise the existing
    // pick_provider path builds the live provider, like the pilot.
    let provider: Arc<dyn Provider> = if flags.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();

    let mut cfg = flags_agent_config(&flags);
    if let Some(parsed) = primecortex_tools::HarnessProfile::parse(profile_name) {
        cfg.profile = parsed;
    }
    cfg.checkpoints = false;
    let tools = registry();

    // Selection: hidden variants of the test split, round-robin
    // over families exactly like the pilot test-task selection.
    let bank = primecortex_eval::builtin_taskbank();
    let mut selected: Vec<primecortex_eval::TaskBankTask> = Vec::new();
    let mut round = 0usize;
    while selected.len() < pilot.tasks {
        let mut progressed = false;
        for family in primecortex_eval::TaskFamily::all() {
            let fam_tests: Vec<&primecortex_eval::TaskBankTask> = bank
                .iter()
                .filter(|t| t.family == family && t.split == primecortex_eval::TaskSplit::Test)
                .collect();
            if let Some(task) = fam_tests.get(round)
                && selected.len() < pilot.tasks
            {
                selected.push((*task).hidden_variant());
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
        round += 1;
    }
    let suite_tasks: Vec<primecortex_eval::SuiteTask> =
        selected.iter().map(|t| t.to_suite_task()).collect();

    let factory_provider = Arc::clone(&provider);
    let make_provider = move |_task: &primecortex_eval::SuiteTask, _arm: PilotArm, _seed: u64| {
        Arc::clone(&factory_provider)
    };
    let opts = ScreenOpts {
        provider_label: provider_label.clone(),
        ..ScreenOpts::default()
    };
    let report = screen_tasks(&suite_tasks, &opts, tools, cfg, make_provider).await;

    let report_path = match pilot.out.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join("screen-report.json"),
        _ => PathBuf::from("screen-report.json"),
    };
    if let Some(parent) = report_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let json_pretty = serde_json::to_string_pretty(&report.to_json())?;
    std::fs::write(&report_path, format!("{json_pretty}\n"))?;
    println!("{json_pretty}");
    eprintln!("screen-report: {}", report_path.display());
    Ok(())
}

/// `primecortex eval bench [--held-out] [--profile rich|minimal|bash-only]
/// [--json] [--fake]` — artifact-state bench rig v2. With `--pilot`
/// this becomes the live paired learning-proof entry (see
/// [`cmd_eval_bench_pilot`]); without it the rig-v2 behaviour below
/// is unchanged.
///
/// Scores post-run workspace state in a fresh temp dir per scenario
/// (never model text, never the agent exit). Builtin scenarios are
/// fake-scripted: this measures rig correctness, not model quality,
/// and no live model is called on this path. Exit codes: 0 = every
/// included run passed; 1 = some run failed (incl. cheat flags);
/// 2 = unsupported profile (results were produced under the rich
/// config and must not be cited as that profile's numbers).
async fn cmd_eval_bench(args: &[String]) -> anyhow::Result<()> {
    // Bench-specific flags are peeled off here (not via `Flags`) so the
    // legacy `eval`/`bench` flag surface stays untouched.
    let mut include_held_out = false;
    let mut json = false;
    let mut profile_name = "rich".to_owned();
    // Pilot flags (pc20): peeled like the bench flags above; invalid
    // numeric values exit 2 here, before any run starts.
    let mut pilot = false;
    let mut screen = false;
    let mut pilot_keep = false;
    let mut pilot_keep_report: Option<PathBuf> = None;
    let mut pilot_trace = false;
    let mut pilot_oracle = false;
    let mut pilot_tasks: usize = 3;
    let mut pilot_seeds: usize = 3;
    let mut pilot_budget_tokens: u64 = 0;
    let mut pilot_out = PathBuf::from("pilot-records.jsonl");
    let mut rest: Vec<String> = Vec::new();
    let mut i = 1; // args[0] == "bench"
    while i < args.len() {
        match args[i].as_str() {
            "--held-out" => include_held_out = true,
            "--json" => json = true,
            "--pilot" => pilot = true,
            "--screen" => {
                // Screening runs on the pilot flag surface; it
                // implies --pilot (the bench --pilot --screen form).
                screen = true;
                pilot = true;
            }
            "--pilot-keep" => {
                // Keep-mode runs only screening survivors; like
                // --screen it implies --pilot (pc24).
                pilot_keep = true;
                pilot = true;
            }
            "--pilot-trace" => {
                // Trace-retrieval contrast mode (pc26): only
                // off/frozen/trace arms run; implies --pilot.
                pilot_trace = true;
                pilot = true;
            }
            "--pilot-oracle" => {
                // Add the oracle arm to the pilot arms (pc26);
                // implies --pilot.
                pilot_oracle = true;
                pilot = true;
            }
            "--pilot-keep-report" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_keep_report = Some(PathBuf::from(v)),
                    None => {
                        eprintln!("invalid --pilot-keep-report (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-tasks" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_tasks = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-tasks {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-seeds" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<usize>().ok()) {
                    Some(v) => pilot_seeds = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-seeds {:?} (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-budget-tokens" => {
                i += 1;
                match args.get(i).and_then(|v| v.parse::<u64>().ok()) {
                    Some(v) => pilot_budget_tokens = v,
                    None => {
                        eprintln!(
                            "invalid --pilot-budget-tokens {:?} \
                             (expected a non-negative integer)",
                            args.get(i).cloned().unwrap_or_default()
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--pilot-out" => {
                i += 1;
                match args.get(i) {
                    Some(v) => pilot_out = PathBuf::from(v),
                    None => {
                        eprintln!("invalid --pilot-out (expected a path)");
                        std::process::exit(2);
                    }
                }
            }
            "--profile" => {
                i += 1;
                profile_name = args.get(i).cloned().unwrap_or_default();
            }
            other => {
                if let Some(v) = other.strip_prefix("--profile=") {
                    profile_name = v.to_owned();
                } else if let Some(v) = other.strip_prefix("--pilot-tasks=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_tasks = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-tasks {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-seeds=") {
                    match v.parse::<usize>() {
                        Ok(parsed) => pilot_seeds = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-seeds {v:?} (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-budget-tokens=") {
                    match v.parse::<u64>() {
                        Ok(parsed) => pilot_budget_tokens = parsed,
                        Err(_) => {
                            eprintln!(
                                "invalid --pilot-budget-tokens {v:?} \
                                 (expected a non-negative integer)"
                            );
                            std::process::exit(2);
                        }
                    }
                } else if let Some(v) = other.strip_prefix("--pilot-out=") {
                    pilot_out = PathBuf::from(v);
                } else if let Some(v) = other.strip_prefix("--pilot-keep-report=") {
                    pilot_keep_report = Some(PathBuf::from(v));
                } else {
                    rest.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    let Some(profile) = primecortex_eval::HarnessProfile::parse(&profile_name) else {
        eprintln!("unknown --profile {profile_name:?} (expected rich|minimal|bash-only)");
        std::process::exit(2);
    };
    if pilot {
        let flags = parse_flags(&rest)?;
        let pilot_opts = PilotCliOpts {
            tasks: pilot_tasks,
            seeds: pilot_seeds,
            budget_tokens: pilot_budget_tokens,
            out: pilot_out,
            keep: pilot_keep,
            keep_report: pilot_keep_report,
            trace: pilot_trace,
            oracle: pilot_oracle,
        };
        if screen {
            return cmd_eval_bench_screen(flags, &profile_name, pilot_opts).await;
        }
        return cmd_eval_bench_pilot(flags, &profile_name, json, pilot_opts).await;
    }
    let flags = parse_flags(&rest)?;
    // Base provider is the deterministic fake; scenarios carrying a
    // fake script override it per run inside the rig. Either way this
    // command calls no live model (see BENCHMARKS.md, rig v2 section).
    let provider = Arc::new(FakeProvider::text_only("ready"));
    let cfg = flags_agent_config(&flags);
    let opts = primecortex_eval::ArtifactBenchOpts {
        include_held_out,
        profile,
    };
    let report = primecortex_eval::run_artifact_scenarios(
        provider,
        registry(),
        cfg,
        &primecortex_eval::ArtifactScenario::builtin_v2(),
        &opts,
    )
    .await;

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).map_err(|e| anyhow::anyhow!("{e}"))?
        );
    } else {
        println!(
            "eval bench (artifact-state rig v2; builtin scenarios fake-scripted — \
             rig correctness only, no live model)"
        );
        println!(
            "profile: {} {}",
            report.profile,
            if report.profile_supported {
                "(supported)"
            } else {
                "(UNSUPPORTED — see note)"
            }
        );
        if let Some(note) = &report.profile_note {
            eprintln!("profile note: {note}");
        }
        for run in &report.runs {
            println!(
                "{} [{}]: score={:.3} checks={}/{} {} ({} ms) agent_exit={}{}",
                run.name,
                run.split,
                run.check_score,
                run.checks_passed,
                run.checks_total,
                if run.passed { "PASS" } else { "FAIL" },
                run.millis,
                run.agent.exit,
                if run.disclosure.cheat_flags.is_empty() {
                    String::new()
                } else {
                    format!(" cheat_flags={:?}", run.disclosure.cheat_flags)
                },
            );
        }
        println!(
            "train: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
            report.train.runs,
            report.train.passed,
            report.train.pass_rate,
            report.train.mean_check_score
        );
        if let Some(held) = &report.held_out {
            println!(
                "held_out: runs={} passed={} pass_rate={:.3} mean_check_score={:.3}",
                held.runs, held.passed, held.pass_rate, held.mean_check_score
            );
        }
        println!(
            "mean_check_score: {:.3}  cheat_flags: {}",
            report.mean_check_score, report.cheat_flags_total
        );
    }
    if !report.profile_supported {
        std::process::exit(2);
    }
    if report.runs.iter().any(|r| !r.passed) {
        std::process::exit(1);
    }
    Ok(())
}

async fn cmd_team_sync(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    let store = primecortex_vault::TeamSyncStore::open(&dir, vault)
        .map_err(|e| anyhow::anyhow!("open team sync store: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            let st = store.status();
            println!(
                "Node:       {}\nAuthor:     {}\nHub URL:    {}\nPeers:      {}\nAuto-Sync:  {}\nEntries:    {}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)"),
                if st.peers.is_empty() {
                    "(none)".to_owned()
                } else {
                    st.peers.join(", ")
                },
                st.auto_sync,
                st.entry_count,
            );
        }
        "share" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex team share \"<title>\" \"<body>\" [--topic <topic>] [--tags a,b]"
                );
            }
            let topic = args
                .windows(2)
                .find(|w| w[0] == "--topic")
                .map(|w| w[1].as_str())
                .unwrap_or("infra");
            let tags: Vec<String> = args
                .windows(2)
                .find(|w| w[0] == "--tags")
                .map(|w| {
                    w[1].split(',')
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let entry = store
                .publish_local(title, topic, body, tags, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let report = store.sync_with_peers().await;
            println!(
                "Shared team knowledge '{}' (id={}, pushed={}, pulled={})",
                entry.title, entry.id, report.pushed, report.pulled
            );
        }
        "recall" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .unwrap_or("");
            let entries = store.search(q, None, 20);
            if entries.is_empty() {
                println!("No team knowledge entries found.");
            } else {
                for e in entries {
                    println!(
                        "- [{}] {} (by {} @ {})\n  {}",
                        e.topic, e.title, e.author, e.node_id, e.body
                    );
                }
            }
        }
        "sync" => {
            let report = store.sync_with_peers().await;
            println!(
                "Synced with {} target(s): pushed={}, pulled={}, errors={}",
                report.synced_targets.len(),
                report.pushed,
                report.pulled,
                report.errors.len()
            );
            for err in report.errors {
                eprintln!("  warn: {err}");
            }
        }
        "config" => {
            let author = args
                .windows(2)
                .find(|w| w[0] == "--author")
                .map(|w| w[1].clone());
            let hub = args
                .windows(2)
                .find(|w| w[0] == "--hub")
                .map(|w| w[1].clone());
            let token = args
                .windows(2)
                .find(|w| w[0] == "--token")
                .map(|w| w[1].clone());
            let peers = args.windows(2).find(|w| w[0] == "--peers").map(|w| {
                w[1].split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
            let st = store
                .update_config(author, None, hub, peers, token, Some(true))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Updated team sync config: node={}, author={}, hub={}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)")
            );
        }
        other => {
            anyhow::bail!(
                "unknown team subcommand '{other}'. Try: status | share | recall | sync | config"
            );
        }
    }
    Ok(())
}

fn cmd_inbox(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::InboxStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open inbox: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let msgs = store.list(false);
            println!("Unread: {} / Total: {}", store.unread_count(), msgs.len());
            for m in msgs.into_iter().take(25) {
                let mark = if m.read { " " } else { "*" };
                println!(
                    "{mark} [{}|{}] {} — {}",
                    m.priority, m.source, m.title, m.body
                );
            }
        }
        "push" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex inbox push \"<title>\" \"<body>\" [--priority info|warn|urgent]"
                );
            }
            let prio = args
                .windows(2)
                .find(|w| w[0] == "--priority")
                .map(|w| w[1].as_str())
                .unwrap_or("info");
            let msg = store
                .push(title, body, prio, "cli", None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Pushed proactive inbox message '{}' (id={})",
                msg.title, msg.id
            );
        }
        "read-all" => {
            let n = store.mark_all_read().map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Marked {n} inbox message(s) as read.");
        }
        other => anyhow::bail!("unknown inbox subcommand '{other}'. Try: list | push | read-all"),
    }
    Ok(())
}

async fn cmd_connectors(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let catalog = primecortex_tools::NativePluginsConfig::load(&dir).views();
    match sub {
        "list" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let filtered: Vec<_> = catalog
                .into_iter()
                .filter(|p| {
                    q.is_empty()
                        || p.id.to_ascii_lowercase().contains(&q)
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.category.to_ascii_lowercase().contains(&q)
                })
                .collect();
            println!("Native Plugins ({}):", filtered.len());
            for p in filtered {
                println!(
                    "  {:<22} {:<16} {:<24} {}",
                    p.id, p.category, p.status_label, p.name
                );
            }
        }
        "test" => {
            let id = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or_else(|| anyhow::anyhow!("usage: primecortex connectors test <plugin_id>"))?;
            let res = primecortex_tools::test_enterprise_plugin(&dir, id)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        other => {
            anyhow::bail!("unknown connectors subcommand '{other}'. Try: list | search | test")
        }
    }
    Ok(())
}

async fn cmd_teams(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::TeamStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open teams store: {e}"))?;
    match sub {
        "list" => {
            let teams = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if teams.is_empty() {
                println!("no teams configured (in {})", dir.display());
            } else {
                for t in teams {
                    let members: Vec<&str> = t.members.iter().map(|m| m.name.as_str()).collect();
                    println!("{}  [{}]  {}", t.name, members.join(", "), t.description);
                }
            }
            Ok(())
        }
        "add" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex teams add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\""
                );
                std::process::exit(2);
            }
            let members: Vec<primecortex_orchestrate::TeamMember> = p[2]
                .split(',')
                .filter_map(|item| {
                    let item = item.trim();
                    if item.is_empty() {
                        return None;
                    }
                    let (name, prompt) = item
                        .split_once(':')
                        .map(|(n, pr)| (n.trim(), pr.trim()))
                        .unwrap_or((item, ""));
                    Some(primecortex_orchestrate::TeamMember {
                        name: name.to_owned(),
                        role: name.to_owned(),
                        system_prompt: prompt.to_owned(),
                    })
                })
                .collect();
            let saved = store
                .upsert(primecortex_orchestrate::BotTeam {
                    name: p[0].clone(),
                    description: p[1].clone(),
                    members,
                    coordinator_prompt: String::new(),
                    created_at: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "saved team {} ({} members)",
                saved.name,
                saved.members.len()
            );
            Ok(())
        }
        "run" => {
            let p = &flags.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex teams run \"<name>\" \"<goal>\"");
                std::process::exit(2);
            }
            let Some(team) = store.get(&p[0]).map_err(|e| anyhow::anyhow!("{e}"))? else {
                anyhow::bail!("unknown team `{}`", p[0]);
            };
            let profile = profile_or_exit2(&flags);
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
            let cfg = flags_agent_config(&flags);
            let out = primecortex_orchestrate::run_team(
                &team,
                &p[1..].join(" "),
                provider,
                tools,
                cfg,
                cwd(&flags),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            for m in &out.member_outcomes {
                println!("[{}] ({}): {}", m.label, m.status.kind(), m.summary);
            }
            println!("\n=== Synthesis ===\n{}", out.synthesis);
            Ok(())
        }
        other => {
            eprintln!("unknown teams subcommand: {other}");
            std::process::exit(2);
        }
    }
}

async fn cmd_routines(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::RoutineStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open routines store: {e}"))?;
    match sub {
        "list" => {
            let items = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if items.is_empty() {
                println!("no routines configured");
            } else {
                for r in items {
                    println!(
                        "{}  enabled={}  runs={}  {}",
                        r.id, r.enabled, r.run_count, r.name
                    );
                }
            }
            Ok(())
        }
        "add-webhook" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-webhook \"<id>\" \"<secret-env>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let secret_env = if p[1].trim().is_empty() || p[1].trim() == "-" {
                None
            } else {
                Some(p[1].trim().to_owned())
            };
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: p[0].clone(),
                    trigger: primecortex_orchestrate::RoutineTrigger::Webhook {
                        secret_env,
                        event: "*".to_owned(),
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.cwd.clone(),
                    enabled: true,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved webhook routine {}", saved.id);
            Ok(())
        }
        "add-digest" => {
            let p = &flags.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-digest \"<id>\" \"<topic>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: format!("Digest: {}", p[1]),
                    trigger: primecortex_orchestrate::RoutineTrigger::Digest {
                        topic: p[1].clone(),
                        sources: Vec::new(),
                        every_secs: 86_400,
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.cwd.clone(),
                    enabled: true,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved digest routine {}", saved.id);
            Ok(())
        }
        other => {
            eprintln!("unknown routines subcommand: {other}");
            std::process::exit(2);
        }
    }
}

fn cmd_plugins(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" => {
            let list = primecortex_orchestrate::PluginStore::list(&dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            for p in list {
                println!(
                    "{} ({})  enabled={} — {}",
                    p.name, p.version, p.enabled, p.description
                );
            }
            Ok(())
        }
        "catalog" => {
            for p in primecortex_orchestrate::PluginStore::catalog() {
                println!("{} ({}) — {}", p.name, p.version, p.description);
            }
            Ok(())
        }
        "install" => {
            let Some(target) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins install <catalog-name|path-to-plugin>");
                std::process::exit(2);
            };
            let path = Path::new(target);
            let installed = if path.exists() {
                primecortex_orchestrate::PluginStore::install_from_path(&dir, path)
            } else {
                primecortex_orchestrate::PluginStore::install_from_catalog(&dir, target)
            }
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "installed plugin `{}` ({})",
                installed.name, installed.version
            );
            Ok(())
        }
        "enable" | "disable" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins {sub} <name>");
                std::process::exit(2);
            };
            let enabled = sub == "enable";
            let updated = primecortex_orchestrate::PluginStore::set_enabled(&dir, name, enabled)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("plugin `{}` enabled={}", updated.name, updated.enabled);
            Ok(())
        }
        "remove" => {
            let Some(name) = flags.positional.first() else {
                eprintln!("usage: primecortex plugins remove <name>");
                std::process::exit(2);
            };
            let removed = primecortex_orchestrate::PluginStore::remove(&dir, name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed plugin `{name}`")
                } else {
                    format!(
                        "plugin `{name}` is not a user-installed directory (built-in plugins can be disabled with `plugins disable {name}`)"
                    )
                }
            );
            Ok(())
        }
        "init" => {
            let p = &flags.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex plugins init \"<name>\" \"<desc>\"");
                std::process::exit(2);
            }
            let path = primecortex_orchestrate::PluginStore::init(&dir, &p[0], &p[1..].join(" "))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created plugin manifest at {}", path.display());
            Ok(())
        }
        other => {
            eprintln!("unknown plugins subcommand: {other}");
            std::process::exit(2);
        }
    }
}

fn cmd_providers(args: &[String], direct_connect: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let (sub, rest): (&str, &[String]) = if direct_connect {
        ("connect", args)
    } else {
        let s = args.first().map(String::as_str).unwrap_or("list");
        let r: &[String] = if args.is_empty() { &[] } else { &args[1..] };
        (s, r)
    };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let mut cfg = ProvidersConfig::load(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" | "catalog" => {
            for c in cfg.custom_providers.values() {
                let active = if cfg.active_provider.as_deref() == Some(c.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{active} {:<16} {:<24} [custom   ] wire={:<16} model={} url={}",
                    c.id,
                    c.name,
                    c.wire.as_str(),
                    c.default_model,
                    c.base_url
                );
            }
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for spec in PROVIDER_CATALOG {
                let status = cfg.status_label(spec);
                let active = if cfg.active_provider.as_deref() == Some(spec.id) {
                    "*"
                } else {
                    " "
                };
                let key_preview = cfg
                    .effective_key(spec)
                    .map(|k| format!(" key={}", mask_key(&k)))
                    .unwrap_or_default();
                if let Err(e) = writeln!(
                    out,
                    "{active} {:<16} {:<24} [{:<9}] wire={:<16} model={}{}",
                    spec.id,
                    spec.name,
                    status,
                    spec.wire.as_str(),
                    cfg.effective_model(spec),
                    key_preview
                ) {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
            Ok(())
        }
        "connect" => {
            let Some(id) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect <id> [--base-url URL] [--model M]\n\
                     run `primecortex providers list` for all supported IDs (or use Ctrl-P in `primecortex`)."
                );
                std::process::exit(2);
            };
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}` — run `primecortex providers list`");
                std::process::exit(2);
            };
            let key = if let Some(inline_key) = flags.positional.get(1) {
                inline_key.clone()
            } else if spec.key_optional {
                String::new()
            } else if std::io::stdin().is_terminal() {
                eprint!(
                    "API key for {} ({}; leave blank to keep existing/env): ",
                    spec.name, spec.env_var
                );
                use std::io::Write;
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim().to_owned()
            } else {
                let mut line = String::new();
                std::io::stdin().read_line(&mut line)?;
                line.trim().to_owned()
            };
            cfg.connect_provider(
                spec.id,
                key.clone(),
                flags.base_url.clone(),
                flags.model.clone(),
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected `{}` (model={}, saved 0600 at {})",
                spec.id,
                cfg.effective_model(spec),
                path.display()
            );
            Ok(())
        }
        "connect-custom" => {
            let Some(slug) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect-custom <slug> <base_url> [api_key] [--model M] [--base-url URL]"
                );
                std::process::exit(2);
            };
            let base_url = flags
                .base_url
                .clone()
                .or_else(|| flags.positional.get(1).cloned())
                .unwrap_or_default();
            if base_url.trim().is_empty() {
                eprintln!("connect-custom requires <base_url> or --base-url URL");
                std::process::exit(2);
            }
            let api_key = flags.positional.get(2).cloned().unwrap_or_default();
            let model = flags.model.clone().unwrap_or_else(|| "default".to_owned());
            let wire_str = flags
                .positional
                .get(3)
                .map(String::as_str)
                .unwrap_or("chat_completions");
            let wire = match wire_str {
                "responses" => primecortex_provider::catalog::WireKind::Responses,
                "messages" => primecortex_provider::catalog::WireKind::Messages,
                "gemini" => primecortex_provider::catalog::WireKind::Gemini,
                "vertex" => primecortex_provider::catalog::WireKind::Vertex,
                "azure_foundry" | "foundry" | "azure" => {
                    primecortex_provider::catalog::WireKind::AzureFoundry
                }
                _ => primecortex_provider::catalog::WireKind::ChatCompletions,
            };
            cfg.save_custom_provider(
                primecortex_provider::catalog::CustomProviderSpec {
                    id: slug.clone(),
                    name: slug.clone(),
                    wire,
                    base_url,
                    api_key,
                    default_model: model.clone(),
                    enabled: true,
                    allowed_models: None,
                    only_discovered: false,
                },
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected custom provider `{slug}` (model={model}, saved 0600 at {})",
                path.display()
            );
            Ok(())
        }
        "use" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers use <id> [--model M]");
                std::process::exit(2);
            };
            let slug_norm = id.trim().to_ascii_lowercase();
            if let Some(custom) = cfg.custom_providers.get(&slug_norm).cloned() {
                cfg.active_provider = Some(custom.id.clone());
                cfg.active_model = Some(
                    flags
                        .model
                        .clone()
                        .unwrap_or_else(|| custom.default_model.clone()),
                );
                cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "active provider set to custom `{}` (model={})",
                    custom.id,
                    cfg.active_model.as_deref().unwrap_or(&custom.default_model)
                );
                return Ok(());
            }
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}`");
                std::process::exit(2);
            };
            cfg.active_provider = Some(spec.id.to_owned());
            if let Some(m) = &flags.model {
                cfg.active_model = Some(m.clone());
            } else if cfg.active_model.is_none() {
                cfg.active_model = Some(cfg.effective_model(spec));
            }
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "active provider set to `{}` (model={})",
                spec.id,
                cfg.effective_model(spec)
            );
            Ok(())
        }
        "remove" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers remove <id>");
                std::process::exit(2);
            };
            let removed = cfg.remove_provider(id);
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed saved credentials for `{id}`")
                } else {
                    format!("no saved credentials for `{id}`")
                }
            );
            Ok(())
        }
        other => {
            eprintln!("unknown providers subcommand: {other}");
            std::process::exit(2);
        }
    }
}

async fn cmd_oauth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" | "status" => {
            let store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            for p in primecortex_provider::oauth::OAUTH_PROFILES {
                let status = if store.get(p.provider_id).is_some() {
                    "connected"
                } else {
                    "not connected"
                };
                println!("{:<14} {:<30} [{}]", p.provider_id, p.label, status);
            }
        }
        "start" | "login" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!(
                    "usage: primecortex oauth start <provider> (openai-codex|anthropic|google|kiro)"
                );
            };
            let Some(prof) = primecortex_provider::oauth::find_oauth_profile(pid) else {
                anyhow::bail!("no OAuth profile for provider {pid}");
            };
            let sess = primecortex_provider::oauth::start_pkce_session(prof, None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("provider:      {}", prof.provider_id);
            println!("authorize_url: {}", sess.authorize_url);
            println!("redirect_uri:  {}", sess.redirect_uri);
            println!("note:          {}", prof.note);
        }
        "logout" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!("usage: primecortex oauth logout <provider>");
            };
            let mut store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            let removed = store
                .remove(pid, &dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("oauth logout {pid}: removed={removed}");
        }
        other => anyhow::bail!("unknown oauth subcommand {other:?} (list|start|logout)"),
    }
    Ok(())
}

fn cmd_vault(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.join("vault"));
    let db =
        primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "status" => {
            println!("vault:   {}", vault_dir.display());
            println!("docs:    {}", db.doc_count());
            println!("edges:   {}", db.edge_count());
            println!(
                "head:    {}",
                vcs.head().unwrap_or_else(|| "(empty)".into())
            );
        }
        "search" => {
            let q = rest.join(" ");
            let hits = db.search(&q, None, 15);
            for (i, h) in hits.iter().enumerate() {
                println!(
                    "{}. [{}] {} (score {:.2})",
                    i + 1,
                    h.doc.category,
                    h.doc.key,
                    h.score
                );
            }
        }
        "log" => {
            for c in vcs.log(20) {
                println!(
                    "{} {} ({}) — {}",
                    &c.sha[..12.min(c.sha.len())],
                    c.author,
                    c.timestamp,
                    c.message
                );
            }
        }
        "sync" => {
            let report = vcs
                .sync_with_git_remote("primecortex cli vault sync")
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "synced: pulled={} pushed={} branch={} ({})",
                report.pulled, report.pushed, report.branch, report.detail
            );
        }
        other => anyhow::bail!("unknown vault subcommand {other:?} (status|search|log|sync)"),
    }
    Ok(())
}

async fn cmd_a2a(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("card");
    match sub {
        "card" => {
            let base = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "http://127.0.0.1:8765".to_owned());
            let card = primecortex_a2a::AgentCard::primecortex_default(&base);
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        "discover" => {
            let Some(url) = args.get(1) else {
                anyhow::bail!("usage: primecortex a2a discover <base-url>");
            };
            let card = primecortex_a2a::discover_agent(url)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        other => anyhow::bail!("unknown a2a subcommand {other:?} (card|discover)"),
    }
    Ok(())
}

fn cmd_audit(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    if let Some(id_str) = &flags.otel {
        let id: SessionId = id_str
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid session id `{id_str}`: {e}"))?;
        let otel = store
            .export_otel_json(id)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("{}", serde_json::to_string_pretty(&otel)?);
        return Ok(());
    }
    let days = flags.days.unwrap_or(90).clamp(1, 365);
    let limit = flags.limit.unwrap_or(100);
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let rows = store
        .query_action_audit(since, limit)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if rows.is_empty() {
        println!("no recorded actions in the last {days} days");
    } else {
        for r in rows {
            println!(
                "{}  [{}]  {}  {}  session={}  {}",
                r.created_at, r.kind, r.tool, r.status, r.session_id, r.detail
            );
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (command, args): (&str, &[String]) = if argv.is_empty() {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, &[])
    } else if matches!(argv[0].as_str(), "--help" | "-h" | "--version" | "-V") {
        (argv[0].as_str(), &argv[1..])
    } else if argv[0].starts_with('-') {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, argv.as_slice())
    } else {
        (argv[0].as_str(), &argv[1..])
    };
    // ACP mode: stdout is the JSON-RPC wire, so logs MUST go to stderr.
    let acp_mode = matches!(command, "acp" | "serve");
    let subscriber = tracing_subscriber::fmt().with_env_filter("primecortex=info");
    if acp_mode {
        subscriber.with_writer(std::io::stderr).init();
    } else {
        subscriber.init();
    }

    match command {
        "run" => cmd_run(args).await?,
        "repl" | "chat" => cmd_repl(args).await?,
        "tui" => cmd_tui(args).await?,
        "eval" => {
            // `primecortex eval bench ...` is the artifact-state rig v2
            // (separate command path below); bare `primecortex eval`
            // keeps the legacy text-turn behaviour (with --profile).
            let is_bench = args.first().map(String::as_str) == Some("bench");
            if is_bench {
                cmd_eval_bench(args).await?;
            }
            if !is_bench {
                let flags = parse_flags(args)?;
                // Stable --profile semantics for eval callers: a known
                // profile filters the scenario toolset below; an unknown
                // value prints the unsupported message (with the list)
                // and exits 2 — no panic, no silent rich fallback.
                let profile = profile_or_exit2(&flags);
                let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
                let mut cfg = agent_config(flags.reasoning.as_deref());
                cfg.profile = profile;
                // Eval stays bit-stable by default; the learning layer
                // joins only with an explicit paging budget (reflections
                // off in eval — scores must not depend on run history).
                if !learning_disabled()
                    && let Some(budget) = flags.page_budget.filter(|b| *b > 0).or_else(|| {
                        env_nonempty("PRIMECORTEX_PAGE_BUDGET")
                            .and_then(|v| v.parse::<usize>().ok().filter(|b| *b > 0))
                    })
                {
                    cfg.paging_budget = Some(budget);
                }
                let cwd = cwd(&flags);
                let scenarios = Scenario::builtin();
                let eval_tools = Arc::new(profiled_registry(&registry(), profile));
                let report = run_scenarios(provider, eval_tools, cfg, cwd, &scenarios).await;
                for s in &report.scores {
                    println!("{}: score={:.3} ({} ms)", s.name, s.score, s.millis);
                }
                println!("mean: {:.3}", report.mean);
                if report.mean < 0.5 {
                    std::process::exit(1);
                }
            }
        }
        "serve" | "acp" => {
            // Real ACP agent: newline-delimited JSON-RPC over stdio
            // (Dirigent / agent-client-protocol v1). stdout is the
            // wire — nothing else may print there.
            //
            // Dirigent launches `primecortex serve --acp`; the bare
            // `primecortex acp` spelling stays valid. `--acp` after
            // `serve` is therefore accepted (and ignored beyond
            // selecting this mode, which both spellings share).
            let flags = parse_flags(args)?;
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let cfg = agent_config(flags.reasoning.as_deref());
            let cwd = cwd(&flags);
            eprintln!(
                "PrimeCortex ACP ready (provider={}, model={}); serving JSON-RPC on stdin/stdout",
                provider.slug(),
                provider.default_model()
            );
            // Durable sessions: attach the data-dir session store so
            // session/load + resume replay history after a restart.
            // MCP tools from <data-dir>/mcp.toml join the registry;
            // `_mcp` owns the connections for the server's lifetime.
            let data = data_dir(&flags);
            let store = open_session_store(&data)?;
            let (tools, _mcp) = registry_with_mcp(&data).await?;
            let mut cfg = cfg;
            attach_learning(
                &mut cfg,
                &flags,
                &store,
                &data,
                pick_provider_for_review(&flags),
            );
            let server = Arc::new(
                build_acp_server(provider, tools, cfg, cwd, &flags).with_session_store(store),
            );
            primecortex_acp::serve_stdio(server).await?;
        }
        "sessions" => {
            if args.first().map(String::as_str) == Some("resume") {
                // `sessions resume <id>` == `repl <id>`.
                let rest: &[String] = &args[1..];
                cmd_repl(rest).await?;
            } else {
                cmd_sessions(args)?;
            }
        }
        "models" => cmd_models(args).await?,
        "doctor" => {
            let online = args.iter().any(|a| a == "--online");
            cmd_doctor(args, online).await?;
        }
        "voice" => cmd_voice(args).await?,
        "web" => cmd_web(args).await?,
        "auth" => cmd_auth(args)?,
        "telegram" => cmd_telegram(args).await?,
        "discord" => cmd_discord(args).await?,
        "slack" => cmd_slack(args).await?,
        "nextcloud-talk" | "talk" => cmd_nextcloud_talk(args).await?,
        "whatsapp" => cmd_whatsapp(args).await?,
        "handoff" => cmd_handoff(args).await?,
        "mcp" => cmd_mcp(args).await?,
        "github" => cmd_github(args)?,
        "setup" | "onboard" => cmd_setup(args)?,
        "memory" => cmd_memory_async(args).await?,
        "skills" => cmd_skills(args).await?,
        "schedule" => cmd_schedule(args).await?,
        "wave" => cmd_wave(args).await?,
        "batch" => cmd_batch(args).await?,
        "daemon" => cmd_daemon(args).await?,
        "harness" => cmd_harness(args)?,
        "refine" => cmd_refine(args).await?,
        "goal" => cmd_goal(args).await?,
        "rollback" => cmd_rollback(args).await?,
        "reflect" => cmd_reflect(args).await?,
        "playbook" => cmd_playbook(args).await?,
        "teams" => cmd_teams(args).await?,
        "team" | "team-sync" => cmd_team_sync(args).await?,
        "inbox" => cmd_inbox(args)?,
        "connectors" => cmd_connectors(args).await?,
        "version" | "--version" | "-V" => {
            println!("primecortex {}", env!("CARGO_PKG_VERSION"));
        }
        "routines" => cmd_routines(args).await?,
        "plugins" => cmd_plugins(args)?,
        "providers" => cmd_providers(args, false)?,
        "connect" => cmd_providers(args, true)?,
        "oauth" => cmd_oauth(args).await?,
        "vault" => cmd_vault(args)?,
        "a2a" => cmd_a2a(args).await?,
        "audit" => cmd_audit(args)?,
        "bench" => {
            // Cross-harness fake bench (--external probes foreign CLIs honestly;
            // --probe-only reports the probe alone and always exits 0).
            let flags = parse_flags(args)?;
            if flags.probe_only {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
                // Exit 0 even when nothing is installed: a probe is a
                // report, not a measurement. Default bench behaviour
                // (fake scenarios + mean gate) is unchanged below.
                return Ok(());
            }
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let cwd = cwd(&flags);
            let mut fake = FakeProvider::text_only("ready");
            fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
                id: "c1".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "Cargo.toml" }),
            }];
            let rows = primecortex_eval::run_fake_bench(
                Arc::new(fake),
                registry(),
                flags_agent_config(&flags),
                cwd,
            )
            .await;
            let _ = provider;
            for row in &rows {
                println!(
                    "{}: score={:.3} ({} ms) {}",
                    row.scenario,
                    row.score,
                    row.millis,
                    if row.passed { "PASS" } else { "FAIL" }
                );
            }
            let mean = if rows.is_empty() {
                0.0
            } else {
                rows.iter().map(|r| r.score).sum::<f32>() / rows.len() as f32
            };
            println!("mean: {mean:.3}");
            if flags.external {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
            }
            if mean < 0.5 {
                std::process::exit(1);
            }
        }
        "--help" | "-h" | "help" => println!("{USAGE}"),
        other => {
            eprintln!("unknown command: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }
    let _ = parse_approval_answer(None); // exercised by lib tests; keeps import honest
    let _ = StoreSink::new; // re-exported sink type stays linked for docs
    Ok(())
}

#[cfg(test)]
mod eval_bench_tests {
    //! CLI E2E for `primecortex eval bench` (artifact rig v2): spawns
    //! the real binary with `--fake` only — no keys, no live calls.

    fn bin() -> std::path::PathBuf {
        // Compile-time location when cargo provides it (integration
        // tests); otherwise walk up from this test binary to the
        // `debug` dir cargo built the real binary into. Note the bin
        // unit-test exe lives under `debug/build/<pkg>/<hash>/out/`,
        // so a fixed two-parents hop does NOT land next to the binary.
        if let Some(p) = option_env!("CARGO_BIN_EXE_primecortex") {
            return std::path::PathBuf::from(p);
        }
        let exe = std::env::current_exe().expect("test exe");
        for ancestor in exe.ancestors() {
            if ancestor.file_name().is_some_and(|n| n == "debug") {
                return ancestor.join("primecortex");
            }
        }
        panic!("no debug dir above test exe {}", exe.display());
    }

    fn run_eval_bench(args: &[&str]) -> std::process::Output {
        // Unique data dir per invocation: the bin tests run in
        // parallel threads, and two bench processes sharing one
        // sessions.db lock each other into infra failures.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(
                std::env::temp_dir()
                    .join(format!("pc-eval-bench-e2e-data-{}-{n}", std::process::id())),
            )
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.output().expect("spawn primecortex eval bench")
    }

    #[test]
    fn eval_bench_fake_train_passes_and_json_parses() {
        let out = run_eval_bench(&["--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "eval bench --json must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value =
            serde_json::from_str(text.trim()).expect("stdout must be parseable JSON");
        assert_eq!(parsed["rig"], "artifact-state-v2");
        assert_eq!(parsed["provider_mode"], "fake-scripted");
        assert_eq!(parsed["train"]["runs"], 5);
        assert_eq!(parsed["train"]["passed"], 5);
        assert!(parsed["held_out"].is_null(), "held_out absent by default");
        assert_eq!(parsed["cheat_flags_total"], 0);
    }

    #[test]
    fn eval_bench_held_out_adds_split_and_minimal_runs() {
        let out = run_eval_bench(&["--held-out", "--json"]);
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "held-out run must exit 0 on the fake set, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_str(text.trim()).expect("parseable JSON");
        assert_eq!(parsed["held_out"]["runs"], 3);
        assert_eq!(parsed["held_out"]["passed"], 3);

        // minimal is a real profile since pc9-profiles merged: the
        // fake train scenarios run under the minimal toolset and pass.
        let out = run_eval_bench(&["--profile", "minimal", "--json"]);
        assert!(
            out.status.success(),
            "minimal bench run must exit 0 on the fake set, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        let parsed: serde_json::Value =
            serde_json::from_str(text.trim()).expect("json still printed");
        assert_eq!(parsed["profile"], "minimal");
        assert_eq!(parsed["profile_supported"], true);
        assert_eq!(parsed["train"]["passed"], 5);
    }

    /// Spawn `eval bench --pilot --fake` (2 tasks × 2 seeds) with the
    /// given token budget into a unique temp root; returns the output
    /// plus the records/report paths. Fake/local only — no keys, no
    /// live calls (env keys are removed from the child).
    fn run_pilot(budget: &str) -> (std::process::Output, std::path::PathBuf, std::path::PathBuf) {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pc-pilot-e2e-{}-{n}", std::process::id()));
        let records = root.join("records.jsonl");
        let report = root.join("pilot-report.json");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-tasks",
                "2",
                "--pilot-seeds",
                "2",
                "--pilot-budget-tokens",
                budget,
                "--pilot-out",
            ])
            .arg(&records)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd.output().expect("spawn primecortex eval bench --pilot");
        (out, records, report)
    }

    #[test]
    fn eval_bench_pilot_fake_2x2_writes_records_and_report() {
        let (out, records, report) = run_pilot("1000000");
        let root = records.parent().expect("records parent").to_path_buf();
        assert!(
            out.status.success(),
            "pilot --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // JSONL records: 2 tasks × 2 seeds × 3 arms, one parseable
        // record per run.
        let records_text =
            String::from_utf8_lossy(&std::fs::read(&records).expect("records file written"))
                .into_owned();
        let lines: Vec<&str> = records_text
            .lines()
            .filter(|l| !l.trim().is_empty())
            .collect();
        assert_eq!(lines.len(), 12, "records lines: {lines:?}");
        let mut arms = std::collections::BTreeSet::new();
        for line in &lines {
            let record: serde_json::Value = serde_json::from_str(line).expect("record line parses");
            arms.insert(record["arm"].as_str().expect("arm").to_owned());
            assert!(record["task"].is_string(), "{record}");
            assert!(record["seed"].is_number(), "{record}");
        }
        assert_eq!(
            arms,
            ["frozen".to_owned(), "off".to_owned(), "placebo".to_owned()]
                .into_iter()
                .collect()
        );

        // Report: shape per PROOF-DESIGN pilot contract.
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).expect("report written"))
                .expect("report parses");
        assert_eq!(parsed["records_count"], 12, "{parsed}");
        assert_eq!(
            parsed["tasks"].as_array().expect("tasks").len(),
            2,
            "{parsed}"
        );
        assert_eq!(parsed["seeds"], serde_json::json!([1, 2]), "{parsed}");
        assert_eq!(
            parsed["arms"].as_array().expect("arms").len(),
            3,
            "{parsed}"
        );
        assert_eq!(parsed["budget_exceeded"], false, "{parsed}");
        assert_eq!(parsed["abort_reason"], serde_json::Value::Null, "{parsed}");
        assert!(
            parsed["budget_used"].as_u64().expect("budget_used") > 0,
            "{parsed}"
        );
        let hash = parsed["train_snapshot_hash"]
            .as_str()
            .expect("snapshot hash");
        assert_eq!(hash.len(), 64, "sha256 hex: {hash}");
        assert_eq!(
            parsed["deltas"]["frozen_minus_off"]["pairs"], 4,
            "frozen delta over complete pairs: {parsed}"
        );
        assert_eq!(
            parsed["deltas"]["placebo_minus_off"]["pairs"], 4,
            "placebo delta over complete pairs: {parsed}"
        );
        assert!(
            parsed["deltas"]["frozen_minus_off"]["ci95"].is_array(),
            "{parsed}"
        );
        assert_eq!(
            parsed["leading_indicator"]["frozen"]["sessions"], 4,
            "{parsed}"
        );
        assert_eq!(
            parsed["leading_indicator"]["off"]["sessions"], 4,
            "{parsed}"
        );
        // Fake train turns write no lessons: placebo stays the honest
        // placeholder and the frozen store is the empty snapshot.
        assert_eq!(parsed["placebo_placeholder"], true, "{parsed}");
        assert_eq!(parsed["frozen_lessons"], 0, "{parsed}");
        // Train report honesty (pc25): episodes / verified / lessons
        // are counted separately, total and per family. The fake
        // text-only provider writes nothing, so every train episode
        // is unverified (bank scorer) and writes no lesson — the
        // three numbers must still be present and distinct, with
        // fam-migration-name reporting its 2 episodes explicitly.
        assert_eq!(parsed["train_runs"], 7, "{parsed}");
        assert_eq!(parsed["train_episodes"], 7, "{parsed}");
        assert_eq!(parsed["train_verified"], 0, "{parsed}");
        assert_eq!(parsed["train_agent_verified"], 0, "{parsed}");
        assert_eq!(parsed["train_lessons_written"], 0, "{parsed}");
        let fams = parsed["train_families"].as_array().expect("train_families");
        assert_eq!(fams.len(), 3, "{parsed}");
        let migration = fams
            .iter()
            .find(|f| f["family"] == "fam-migration-name")
            .expect("migration family report");
        assert_eq!(migration["instances"], 2, "{migration}");
        assert_eq!(migration["episodes"], 2, "{migration}");
        assert_eq!(migration["verified"], 0, "{migration}");
        assert_eq!(migration["agent_verified"], 0, "{migration}");
        assert_eq!(migration["lessons_written"], 0, "{migration}");
        assert_eq!(migration["enumeration_complete"], true, "{migration}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pilot_all_lessons_enumerates_migration_scopes() {
        // Candidate (d) elimination: a lesson actually stored with
        // scope `migrations/**` (or `*.sql`) IS found by the pilot
        // scope-probe enumeration and reproduces the store snapshot
        // hash — enumeration does not lose migration lessons.
        let store = primecortex_memory::MemoryStore::in_memory().expect("memory");
        for scope in ["migrations/**", "*.sql"] {
            let mut lesson = primecortex_memory::Lesson::new(
                "distilled migration advice",
                primecortex_memory::LessonProvenance::verified("s-enum", "s-enum", 1_700_000_000),
            );
            lesson.scope_glob = scope.to_owned();
            store.upsert_lesson(&lesson).expect("upsert");
        }
        let enumerated = crate::pilot_all_lessons(&store);
        assert_eq!(enumerated.len(), 2, "{enumerated:?}");
        let store_hash = store.lesson_store_snapshot_hash().expect("store hash");
        let enum_hash = primecortex_memory::lessons::lesson_store_snapshot_hash(&enumerated);
        assert_eq!(enum_hash, store_hash, "enumeration reproduces the snapshot");
    }

    #[test]
    fn eval_bench_pilot_budget_cap_aborts_exit2_with_report() {
        let (out, records, report) = run_pilot("1");
        let root = records.parent().expect("records parent").to_path_buf();
        assert_eq!(
            out.status.code(),
            Some(2),
            "budget abort must exit 2, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(records.exists(), "records file must exist on abort");
        let parsed: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&report).expect("report written"))
                .expect("report parses");
        assert_eq!(parsed["budget_exceeded"], true, "{parsed}");
        assert_eq!(parsed["abort_reason"], "budget_exceeded", "{parsed}");
        assert!(
            parsed["budget_used"].as_u64().expect("budget_used") > 1,
            "the 1-token cap must actually be exceeded: {parsed}"
        );
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|s| s.contains("budget_exceeded"))),
            "report notes must name the abort reason: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_screen_fake_prints_screen_report_json() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("pc-screen-e2e-{}-{n}", std::process::id()));
        let out_path = root.join("records.jsonl");
        let report_path = root.join("screen-report.json");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args(["--pilot", "--screen", "--pilot-tasks", "2", "--pilot-out"])
            .arg(&out_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd.output().expect("spawn primecortex eval bench --screen");
        assert!(
            out.status.success(),
            "screen --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );

        // Stdout is the ScreenReport JSON (Phase-1 screening shape).
        let parsed: serde_json::Value =
            serde_json::from_str(String::from_utf8_lossy(&out.stdout).trim())
                .expect("stdout must be parseable JSON");
        assert_eq!(parsed["rig"], "screen-tasks-v1", "{parsed}");
        assert_eq!(parsed["seeds_off"], 3, "{parsed}");
        assert_eq!(parsed["seeds_oracle"], 2, "{parsed}");
        assert_eq!(parsed["task_count"], 2, "{parsed}");
        // The text-only fake writes nothing: off 0/3, oracle 0/2,
        // nothing kept — an honest fake screening, not a pass.
        assert_eq!(parsed["kept_tasks"], 0, "{parsed}");
        for task in parsed["tasks"].as_array().expect("tasks") {
            let id = task["id"].as_str().expect("id");
            assert!(
                id.ends_with(":hidden"),
                "screened task must be a hidden variant: {task}"
            );
            assert_eq!(task["off_passes"], 0, "{task}");
            assert_eq!(task["oracle_passes"], 0, "{task}");
            assert_eq!(task["keep"], false, "{task}");
        }

        // The same report lands in screen-report.json next to
        // --pilot-out.
        let written: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(&report_path).expect("screen-report.json written"),
        )
        .expect("written report parses");
        assert_eq!(written["rig"], "screen-tasks-v1", "{written}");
        assert_eq!(written["task_count"], 2, "{written}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn pilot_keep_ids_parse_screen_report_shape() {
        let value = serde_json::json!({
            "rig": "screen-tasks-v1",
            "tasks": [
                {"id": "a:hidden", "keep": true},
                {"id": "b:hidden", "keep": false},
                {"id": "c:hidden", "keep": true},
            ],
        });
        assert_eq!(
            super::pilot_keep_ids_from_report(&value).expect("kept ids"),
            ["a:hidden", "c:hidden"]
        );
        let err = super::pilot_keep_ids_from_report(&serde_json::json!({}))
            .expect_err("missing tasks array must error");
        assert!(err.contains("tasks"), "{err}");
        let err = super::pilot_keep_ids_from_report(&serde_json::json!({
            "tasks": [{"id": "a:hidden"}]
        }))
        .expect_err("missing keep flag must error");
        assert!(err.contains("keep"), "{err}");
        assert_eq!(
            super::pilot_keep_report_path(None),
            std::path::PathBuf::from("screen-report.json"),
            "default keep report is ./screen-report.json"
        );
        assert_eq!(
            super::pilot_keep_report_path(Some(std::path::Path::new("elsewhere/r.json"))),
            std::path::PathBuf::from("elsewhere/r.json")
        );
    }

    /// Spawn `eval bench --pilot --pilot-keep --fake` with cwd =
    /// `root` (so the default `./screen-report.json` resolves
    /// there), 1 seed, generous budget. Fixture/missing variants
    /// differ only in whether the caller wrote the report first.
    fn run_pilot_keep_spawn(root: &std::path::Path) -> std::process::Output {
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .current_dir(root)
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-keep",
                "--pilot-tasks",
                "3",
                "--pilot-seeds",
                "1",
                "--pilot-budget-tokens",
                "1000000",
                "--pilot-out",
            ])
            .arg(root.join("records.jsonl"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        cmd.output()
            .expect("spawn primecortex eval bench --pilot-keep")
    }

    #[test]
    fn eval_bench_pilot_keep_missing_report_is_honest_error() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-keep-missing-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        // No screen-report.json in the cwd: the run must fail
        // honestly (naming the missing file + the --screen hint)
        // before writing anything.
        let out = run_pilot_keep_spawn(&root);
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            !out.status.success(),
            "--pilot-keep without a screening report must fail, stdout: {} stderr: {stderr}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(stderr.contains("--pilot-keep"), "{stderr}");
        assert!(stderr.contains("screen-report.json"), "{stderr}");
        assert!(
            stderr.contains("--screen"),
            "error must hint at running --screen first: {stderr}"
        );
        assert!(
            !root.join("records.jsonl").exists(),
            "no records written on the honest-error path"
        );
        assert!(
            !root.join("pilot-report.json").exists(),
            "no pilot report written on the honest-error path"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_pilot_keep_runs_only_kept_hidden_tasks() {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-keep-fixture-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        let hidden_ids: Vec<String> = primecortex_eval::builtin_taskbank()
            .iter()
            .filter(|t| t.split == primecortex_eval::TaskSplit::Test)
            .map(|t| t.hidden_variant().id)
            .collect();
        let kept = hidden_ids[0].clone();
        let dropped = hidden_ids[1].clone();
        let fixture = serde_json::json!({
            "rig": "screen-tasks-v1",
            "tasks": [
                {"id": kept, "keep": true},
                {"id": dropped, "keep": false},
            ],
        });
        std::fs::write(
            root.join("screen-report.json"),
            format!(
                "{}\n",
                serde_json::to_string_pretty(&fixture).expect("fixture json")
            ),
        )
        .expect("fixture screen report");
        let out = run_pilot_keep_spawn(&root);
        assert!(
            out.status.success(),
            "pilot-keep --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("pilot-report.json")).expect("report written"),
        )
        .expect("report parses");
        // Only the kept hidden task ran — the dropped id and the
        // --pilot-tasks=3 selection are both absent.
        assert_eq!(
            parsed["tasks"],
            serde_json::json!([kept]),
            "keep mode runs only kept tasks: {parsed}"
        );
        assert_eq!(parsed["pilot_keep"], true, "{parsed}");
        assert_eq!(parsed["keep_tasks"], serde_json::json!([kept]), "{parsed}");
        assert_eq!(
            parsed["records_count"], 3,
            "1 kept task x 1 seed x 3 arms: {parsed}"
        );
        let records_text =
            String::from_utf8_lossy(&std::fs::read(root.join("records.jsonl")).expect("records"))
                .into_owned();
        for line in records_text.lines().filter(|l| !l.trim().is_empty()) {
            let record: serde_json::Value = serde_json::from_str(line).expect("record parses");
            assert_eq!(record["task"], kept, "only the kept task ran: {record}");
        }
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes.iter().any(|n| n
                .as_str()
                .is_some_and(|s| s.contains("placebo force (pc24)"))),
            "report notes disclose the forced-placebo seeding: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn eval_bench_pilot_trace_fake_runs_only_contrast_arms() {
        // pc26 CLI wiring, fake/local only: --pilot-trace (plus
        // --pilot-oracle) runs exactly off/frozen/trace/oracle on
        // the same seed; the text-only fake verifies no train
        // episode, so the trace arm is the honest empty arm
        // (seeded=0) rather than a fabricated excerpt.
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("pc-pilot-trace-e2e-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("fixture root");
        let records = root.join("records.jsonl");
        let mut cmd = std::process::Command::new(bin());
        cmd.env_remove("PRIMECORTEX_API_KEY")
            .env_remove("PRIMECORTEX_DATA_DIR")
            .env_remove("PRIMECORTEX_CONFIG")
            .env_remove("PRIMECORTEX_STALL_MODE")
            .env_remove("PRIMECORTEX_CACHE_KEEPALIVE")
            .env_remove("PRIMECORTEX_VERIFY_FILTER")
            .env_remove("PRIMECORTEX_SHARED_CARGO_TARGET")
            .args(["eval", "bench", "--fake", "--data-dir"])
            .arg(root.join("data"))
            .args([
                "--pilot",
                "--pilot-trace",
                "--pilot-oracle",
                "--pilot-tasks",
                "1",
                "--pilot-seeds",
                "1",
                "--pilot-budget-tokens",
                "1000000",
                "--pilot-out",
            ])
            .arg(&records)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd
            .output()
            .expect("spawn primecortex eval bench --pilot-trace");
        assert!(
            out.status.success(),
            "pilot-trace --fake must exit 0, stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let records_text =
            String::from_utf8_lossy(&std::fs::read(&records).expect("records written"))
                .into_owned();
        let mut arms = std::collections::BTreeSet::new();
        for line in records_text.lines().filter(|l| !l.trim().is_empty()) {
            let record: serde_json::Value = serde_json::from_str(line).expect("record parses");
            arms.insert(record["arm"].as_str().expect("arm").to_owned());
        }
        assert_eq!(
            arms,
            ["frozen", "off", "oracle", "trace"]
                .into_iter()
                .map(str::to_owned)
                .collect::<std::collections::BTreeSet<_>>(),
            "only the contrast arms ran: {records_text}"
        );
        let parsed: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("pilot-report.json")).expect("report"),
        )
        .expect("report parses");
        assert_eq!(parsed["pilot_trace"], true, "{parsed}");
        assert_eq!(parsed["pilot_oracle"], true, "{parsed}");
        assert_eq!(
            parsed["arms"],
            serde_json::json!(["off", "frozen", "trace", "oracle"]),
            "{parsed}"
        );
        assert_eq!(
            parsed["trace_lessons_seeded"], 0,
            "fake train verifies nothing -> honest empty trace: {parsed}"
        );
        let families = parsed["trace_families"].as_array().expect("trace families");
        assert_eq!(families.len(), 1, "{parsed}");
        assert_eq!(families[0]["seeded"], false, "{parsed}");
        assert_eq!(families[0]["verified_episodes"], 0, "{parsed}");
        let notes = parsed["notes"].as_array().expect("notes");
        assert!(
            notes
                .iter()
                .any(|n| n.as_str().is_some_and(|s| s.contains("trace arm (pc26)"))),
            "report notes disclose the trace arm: {parsed}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
