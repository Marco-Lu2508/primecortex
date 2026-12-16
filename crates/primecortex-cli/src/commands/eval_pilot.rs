//! `eval bench --pilot/--screen/--pilot-keep/--pilot-trace` paired
//! learning-proof rig: pilot flag parsing and the pilot runner.
//! The single `cmd_eval_bench_pilot` function is preserved intact
//! (it carries its original `too_many_lines` allowance).

use super::*;

/// Parsed `--pilot*` flags for `eval bench --pilot` (peeled in
/// [`cmd_eval_bench`], like the existing bench flags).
pub(crate) struct PilotCliOpts {
    pub(crate) tasks: usize,
    pub(crate) seeds: usize,
    pub(crate) budget_tokens: u64,
    pub(crate) out: PathBuf,
    /// `--pilot-keep` (pc24): run only the hidden tasks the
    /// screening report kept, instead of the `--pilot-tasks`
    /// round-robin selection.
    pub(crate) keep: bool,
    /// `--pilot-keep-report PATH`: screening report to read the
    /// keep list from. `None` = `./screen-report.json` in the cwd.
    pub(crate) keep_report: Option<PathBuf>,
    /// `--pilot-trace` (pc26): run only the contrast arms
    /// `off`/`frozen`/`trace` (trace-retrieval arm: one top-1
    /// verified-episode excerpt lesson per task family, collected
    /// in memory during the train phase) instead of the default
    /// `off`/`placebo`/`frozen` arms. Implies `--pilot`.
    pub(crate) trace: bool,
    /// `--pilot-oracle` (pc26): additionally run the `oracle` arm
    /// (one hand-written family lesson per task) next to the
    /// selected arms. Implies `--pilot`.
    pub(crate) oracle: bool,
}

/// Report path derived from the records path: `pilot-report.json`
/// next to `--pilot-out` (default: `./pilot-report.json`).
pub(crate) fn pilot_report_path_for(out: &Path) -> PathBuf {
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
pub(crate) fn pilot_keep_report_path(explicit: Option<&Path>) -> PathBuf {
    match explicit {
        Some(p) => p.to_path_buf(),
        None => PathBuf::from("screen-report.json"),
    }
}

/// Kept task ids from a parsed screening report (`ScreenReport`
/// JSON: `tasks[]` with string `id` and boolean `keep`), in
/// report order. Malformed shapes are honest errors naming the
/// offending entry — a keep list is never guessed.
pub(crate) fn pilot_keep_ids_from_report(value: &serde_json::Value) -> Result<Vec<String>, String> {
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
pub(crate) fn pilot_all_lessons(
    store: &primecortex_memory::MemoryStore,
) -> Vec<primecortex_memory::Lesson> {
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
pub(crate) async fn cmd_eval_bench_pilot(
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
    let provider: Arc<dyn Provider> = if flags.common.fake {
        Arc::new(FakeProvider::text_only("ready"))
    } else {
        pick_provider_for_role(&flags, flags_role(&flags))?
    };
    let provider_label = provider.slug().to_owned();
    let model_label = provider.default_model().to_owned();
    notes.push(format!(
        "pilot provider: slug={provider_label} model={model_label} fake={}",
        flags.common.fake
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
                .with_observer(recorder.clone())
                // Code Mode gate (A3): pilot train turns run inner
                // codemode calls through guardrails like every
                // other surface.
                .with_codemode_gate(session_id.clone());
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
    // Built outside the report_json macro (recursion limit).
    let validity_json = pilot_report.as_ref().map_or(serde_json::Value::Null, |r| {
        serde_json::json!({
            "placebo_inclusion_rate": r.validity.placebo_inclusion_rate,
            "placebo_gate_passed": r.validity.placebo_gate_passed,
            "leading_indicator_passed": r.validity.leading_indicator_passed,
            "token_coverage": r.validity.token_coverage,
            "batch_valid": r.validity.batch_valid,
            "failed_gates": r.validity.failed_gates(),
        })
    });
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
    // Inserted post-construction (macro recursion limit).
    let mut report_json = report_json;
    if let serde_json::Value::Object(map) = &mut report_json {
        map.insert("validity".to_owned(), validity_json);
    }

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
    // Wave 4 pilot validity (the one allowed eval_pilot touch): a
    // live (non-fake) batch that fails any validity gate is refused
    // loudly — deltas from an invalid batch are not interpretable.
    if !flags.common.fake
        && let Some(report) = &pilot_report
        && !report.validity.batch_valid
    {
        eprintln!(
            "BATCH INVALID: {}",
            report.validity.failed_gates().join(", ")
        );
        std::process::exit(2);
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

#[cfg(test)]
mod eval_bench_tests;
