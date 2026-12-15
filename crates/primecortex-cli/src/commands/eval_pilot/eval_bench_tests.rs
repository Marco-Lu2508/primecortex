//! Black-box `eval bench` rig tests (spawn the built binary) plus the
//! direct `pilot_all_lessons`/`pilot_keep_ids_from_report` unit tests.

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
