// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T18 offline tests: bank loader, schema, pilot mapping, report
//! rendering, live-guard refusals and a full fake dry-run over the
//! committed bank. No live model, no network beyond loopback
//! (browser rows honestly skip without Chromium), no writes into
//! the repository checkout (results go to temp dirs).

use primecortex_eval::harness_bench::{
    ApprovalPolicy, BenchRow, FixtureServer, SCHEMA_VERSION, TaskKind, estimate_cost_usd,
    load_bank, pilot_record_to_row, render_report, resolve_mode, run_bank, summarise_spend,
};
use primecortex_eval::suite::{PilotArm, PilotRecord, PilotReport, PilotValidity};
use primecortex_provider::Provider;
use primecortex_provider::fake::{FakeProvider, ScriptedToolProvider};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn committed_bank() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bench/taskbank")
}

fn sample_row(harness: &str, arm: &str, passed: bool, score: f64) -> BenchRow {
    BenchRow {
        schema_version: SCHEMA_VERSION,
        run_id: format!("synthetic-{harness}-{arm}"),
        bank_name: "neutral-v1".to_owned(),
        bank_version: 1,
        task_id: "some-task".to_owned(),
        kind: "artifact".to_owned(),
        harness: harness.to_owned(),
        arm: arm.to_owned(),
        model: "synthetic-model".to_owned(),
        provider_slug: "synthetic".to_owned(),
        seed: 0,
        passed,
        score,
        steps: Some(3),
        input_tokens: Some(1000),
        output_tokens: Some(500),
        wall_ms: 120,
        cost_usd: Some(0.01),
        started_at_unix: 1_700_000_000,
        git_sha: "synthetic".to_owned(),
        host_cpu: "synthetic".to_owned(),
        note: None,
    }
}

#[test]
fn committed_bank_loads_and_validates() {
    let bank = load_bank(&committed_bank()).expect("committed bank must load");
    assert_eq!(bank.version, 3);
    assert_eq!(
        bank.tasks.len(),
        37,
        "{:?}",
        bank.tasks.iter().map(|t| &t.id).collect::<Vec<_>>()
    );
    let count = |k: TaskKind| bank.tasks.iter().filter(|t| t.kind == k).count();
    assert_eq!(count(TaskKind::Artifact), 6);
    assert_eq!(count(TaskKind::Browser), 13);
    assert_eq!(count(TaskKind::Shell), 11);
    assert_eq!(count(TaskKind::Code), 7);
    // v2 ids remain as the regression subset (T30).
    for id in [
        "write-greeting",
        "edit-notes",
        "multi-file-output",
        "research-notes",
        "fix-config",
        "cleanup-extra",
        "browser-festival-headline",
        "browser-city-population",
        "browser-ticket-office",
        "shell-count-files",
        "shell-grep-errors",
        "shell-name-report",
    ] {
        assert!(
            bank.tasks.iter().any(|t| t.id == id),
            "v2 task {id} missing"
        );
    }
    // Learning track: >= 3 families of >= 4 instances (T30).
    let mut families: Vec<String> = bank
        .tasks
        .iter()
        .map(|t| t.family.clone())
        .filter(|f| !f.is_empty())
        .collect();
    families.sort();
    families.dedup();
    assert!(families.len() >= 3, "families: {families:?}");
    for family in &families {
        let instances: Vec<u64> = bank
            .tasks
            .iter()
            .filter(|t| &t.family == family)
            .map(|t| t.instance)
            .collect();
        assert!(instances.len() >= 4, "{family}: {instances:?}");
    }
    for task in &bank.tasks {
        assert!(!task.checks.is_empty(), "{} has no checks", task.id);
        assert!(task.seed_path.exists(), "{} seed missing", task.id);
        assert!(
            !task.prompt_text.trim().is_empty(),
            "{} prompt empty",
            task.id
        );
    }
    // v2 fix (T25 item 5): the multi-file-output b.txt check asks
    // for exactly "B" — the prompt never demands a trailing newline.
    let multi = bank
        .tasks
        .iter()
        .find(|t| t.id == "multi-file-output")
        .expect("multi-file-output task");
    assert!(multi.checks.iter().any(|c| matches!(
        c,
        primecortex_eval::ArtifactCheck::FileContains { path, needle }
            if path == "out/b.txt" && needle == "B"
    )));
}

#[test]
fn loader_rejects_escaping_check_path() {
    let dir = std::env::temp_dir().join(format!(
        "pc-harness-bank-bad-{}-{}",
        std::process::id(),
        uuid_like()
    ));
    std::fs::create_dir_all(dir.join("seed")).expect("mkdir");
    std::fs::write(dir.join("prompt.txt"), "do it\n").expect("prompt");
    std::fs::write(
        dir.join("bank.toml"),
        "version = 1\nname = \"bad\"\n\n[[tasks]]\nid = \"x\"\nkind = \"artifact\"\n\
         prompt = \"prompt.txt\"\nseed = \"seed\"\ntimeout_secs = 10\n\n\
         [[tasks.checks]]\ntype = \"file_exists\"\npath = \"../evil.txt\"\n",
    )
    .expect("toml");
    let err = load_bank(&dir).expect_err("escaping path must fail");
    assert!(err.contains("escapes"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

fn uuid_like() -> String {
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    )
}

#[test]
fn schema_round_trips_jsonl() {
    let row = sample_row("primecortex", "fake", true, 1.0);
    let line = serde_json::to_string(&row).expect("serialize");
    let back: BenchRow = serde_json::from_str(&line).expect("parse");
    assert_eq!(back, row);
    // Pre-note row files (no `note` field) still parse.
    let mut value = serde_json::to_value(&row).expect("value");
    value.as_object_mut().expect("object").remove("note");
    let back: BenchRow = serde_json::from_value(value).expect("parse without note");
    assert_eq!(back.note, None);
    assert_eq!(back.schema_version, 1);
}

#[test]
fn pilot_record_maps_into_shared_schema() {
    let record = PilotRecord {
        task: "family-task-1".to_owned(),
        arm: PilotArm::Frozen,
        seed: 7,
        passed: true,
        score: 0.5,
        steps: 4,
        prompt_tokens: Some(900),
        completion_tokens: Some(100),
        wall_ms: 42,
        note: Some("seeded note".to_owned()),
        ..Default::default()
    };
    let report = PilotReport {
        provider_label: "fake".to_owned(),
        arms: vec![PilotArm::Frozen],
        seeds: vec![7],
        order_seed: 0,
        bootstrap_resamples: 0,
        bootstrap_seed: 0,
        records: vec![record.clone()],
        deltas: Vec::new(),
        leading_indicators: Vec::new(),
        efficiency: Vec::new(),
        placebo_placeholder: false,
        trace_excerpt_families: Vec::new(),
        notes: Vec::new(),
        validity: PilotValidity {
            placebo_inclusion_rate: None,
            placebo_gate_passed: false,
            leading_indicator_passed: false,
            token_coverage: 1.0,
            batch_valid: false,
        },
    };
    let row = pilot_record_to_row(&record, &report);
    assert_eq!(row.harness, "primecortex-pilot");
    assert_eq!(row.arm, "frozen");
    assert_eq!(row.task_id, "family-task-1");
    assert_eq!(row.seed, 7);
    assert!(row.passed);
    assert_eq!(row.input_tokens, Some(900));
    assert_eq!(row.output_tokens, Some(100));
    assert_eq!(row.cost_usd, None);
    assert_eq!(row.note.as_deref(), Some("seeded note"));
}

#[test]
fn report_renders_hermes_row_and_separates_fake() {
    let rows = vec![
        sample_row("hermes", "live", true, 0.75),
        sample_row("primecortex", "live", false, 0.25),
        sample_row("primecortex", "fake", true, 1.0),
    ];
    let text = render_report(&rows);
    assert!(text.contains("| hermes | live | 1/1 |"), "{text}");
    assert!(text.contains("| primecortex | live | 0/1 |"), "{text}");
    assert!(
        text.contains("Offline contract run — not model quality"),
        "{text}"
    );
    // The fake block must not merge into the live aggregate: the
    // live primecortex row stays 0/1 (not 1/2).
    assert!(text.contains("| primecortex | fake | 1/1 |"), "{text}");
    // Live primecortex stays a separate 0/1 row (no merged 1/2 aggregate).
    assert!(text.contains("| primecortex | live | 0/1 |"), "{text}");
}

#[test]
fn estimate_math_uses_higher_rate() {
    // 12 tasks x 2 runs x 60_000 tokens = 1.44M tokens at max(2, 6) = $6/1M.
    let est = estimate_cost_usd(12, 2, 2.0, 6.0);
    assert!(
        (est - 1_440_000.0 * 6.0 / 1_000_000.0).abs() < 1e-9,
        "{est}"
    );
    let est2 = estimate_cost_usd(12, 2, 6.0, 2.0);
    assert!((est - est2).abs() < 1e-9);
}

struct CountingProvider {
    inner: FakeProvider,
    calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl Provider for CountingProvider {
    fn slug(&self) -> &str {
        self.inner.slug()
    }
    fn default_model(&self) -> &str {
        self.inner.default_model()
    }
    async fn stream(
        &self,
        req: primecortex_provider::CompletionRequest,
    ) -> primecortex_types::Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                    > + Send,
            >,
        >,
    > {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.stream(req).await
    }
}

#[test]
fn live_guard_refusals_happen_before_any_provider_call() {
    let calls = Arc::new(AtomicUsize::new(0));
    let _provider = CountingProvider {
        inner: FakeProvider::text_only("ready"),
        calls: Arc::clone(&calls),
    };
    // --fake + --live together.
    let err = resolve_mode(
        true,
        true,
        true,
        12,
        1,
        1,
        "paid-model",
        Some(1.0),
        Some(2.0),
        0.0,
        0,
        None,
    )
    .expect_err("fake+live must refuse");
    assert!(err.contains("mutually exclusive"), "{err}");
    // --live without acknowledgement: estimate printed, nothing run.
    let err = resolve_mode(
        false,
        true,
        false,
        12,
        1,
        1,
        "paid-model",
        Some(1.0),
        Some(2.0),
        0.0,
        0,
        None,
    )
    .expect_err("unacked live must refuse");
    assert!(err.contains("i-understand-cost"), "{err}");
    assert!(err.contains("live cost estimate"), "{err}");
    assert!(err.contains("nothing was run"), "{err}");
    // Optional cap set + paid estimate over it: refuse.
    let err = resolve_mode(
        false,
        true,
        true,
        12,
        1,
        1,
        "paid-model",
        Some(100.0),
        Some(100.0),
        0.0,
        0,
        Some(1.0),
    )
    .expect_err("over-cap must refuse");
    assert!(err.contains("exceeds"), "{err}");
    // Optional cap set + unknown-price model without caller prices: refuse.
    let err = resolve_mode(
        false,
        true,
        true,
        12,
        1,
        1,
        "paid-model",
        None,
        None,
        0.0,
        0,
        Some(50.0),
    )
    .expect_err("unverifiable cost under a cap must refuse");
    assert!(err.contains("no known price"), "{err}");
    // Exactly one price flag: refuse.
    let err = resolve_mode(
        false,
        true,
        true,
        12,
        1,
        1,
        "paid-model",
        Some(1.0),
        None,
        0.0,
        0,
        None,
    )
    .expect_err("half prices must refuse");
    assert!(err.contains("together"), "{err}");
    // Default (neither flag) is fake; acked free-model live resolves
    // with no cap and no caller prices (price table prices it 0).
    assert_eq!(
        resolve_mode(
            false,
            false,
            false,
            12,
            1,
            1,
            "paid-model",
            None,
            None,
            0.0,
            0,
            None
        )
        .expect("fake ok"),
        primecortex_eval::BenchMode::Fake
    );
    assert_eq!(
        resolve_mode(
            false,
            true,
            true,
            12,
            1,
            1,
            "meta/muse-ember-1.1",
            None,
            None,
            0.0,
            0,
            None
        )
        .expect("free live ok"),
        primecortex_eval::BenchMode::Live
    );
    // Free model under a set cap: estimate 0 never exceeds it.
    assert_eq!(
        resolve_mode(
            false,
            true,
            true,
            12,
            1,
            1,
            "meta/muse-ember-1.1",
            None,
            None,
            0.0,
            0,
            Some(0.0)
        )
        .expect("free under cap ok"),
        primecortex_eval::BenchMode::Live
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "guard must never call the provider"
    );
}

#[test]
fn spend_summary_counts_unknown_cost_rows() {
    let mut unknown = sample_row("primecortex", "live", true, 1.0);
    unknown.cost_usd = None;
    let summary = summarise_spend(&[sample_row("primecortex", "live", true, 1.0), unknown]);
    assert_eq!(summary.rows, 2);
    assert_eq!(summary.unknown_rows, 1);
    assert!((summary.spent_usd - 0.01).abs() < 1e-12);
}

#[test]
fn live_guard_fails_closed_on_bad_prices_caps_and_unknown_spend() {
    // PROV-4 regression: NaN/inf/negative prices and caps refuse;
    // unknown-cost ledger history under a cap refuses.
    let base = |price_in, price_out, spent, unknown, cap| {
        resolve_mode(
            false,
            true,
            true,
            12,
            1,
            1,
            "paid-model",
            price_in,
            price_out,
            spent,
            unknown,
            cap,
        )
    };
    let err = base(Some(f64::NAN), Some(f64::NAN), 0.0, 0, Some(10.0))
        .expect_err("NaN prices must refuse");
    assert!(err.contains("finite, non-negative"), "{err}");
    let err = base(Some(-1.0), Some(1.0), 0.0, 0, None).expect_err("negative price must refuse");
    assert!(err.contains("finite, non-negative"), "{err}");
    let err = base(Some(1.0), Some(1.0), 0.0, 0, Some(f64::INFINITY))
        .expect_err("infinite cap must refuse");
    assert!(err.contains("budget cap must be finite"), "{err}");
    let err = base(Some(1.0), Some(1.0), 0.0, 2, Some(10.0))
        .expect_err("unknown-cost history under a cap must refuse");
    assert!(err.contains("unknown cost"), "{err}");
    // Unknown history WITHOUT a cap still runs (documented posture).
    assert_eq!(
        base(Some(1.0), Some(1.0), 0.0, 2, None).expect("no cap: unknown rows tolerated"),
        primecortex_eval::BenchMode::Live
    );
    // Non-finite/negative ledger rows count as unknown, not spend.
    let mut negative = sample_row("primecortex", "live", true, 1.0);
    negative.cost_usd = Some(-5.0);
    let mut nan_row = sample_row("primecortex", "live", true, 1.0);
    nan_row.cost_usd = Some(f64::NAN);
    let summary = summarise_spend(&[negative, nan_row]);
    assert_eq!(summary.unknown_rows, 2);
    assert_eq!(summary.spent_usd, 0.0);
    // Huge runs saturate the estimate instead of wrapping small.
    assert_eq!(
        primecortex_eval::estimate_tokens(usize::MAX, usize::MAX, usize::MAX),
        u64::MAX
    );
}

#[tokio::test]
async fn fake_dry_run_over_committed_bank() {
    let bank = load_bank(&committed_bank()).expect("bank loads");
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let rows = run_bank(&bank, provider, &Default::default()).await;
    assert_eq!(rows.len(), 37, "{rows:?}");
    for row in &rows {
        assert_eq!(row.arm, "fake", "{row:?}");
        assert_eq!(row.harness, "primecortex", "{row:?}");
        assert_eq!(row.schema_version, 1);
        assert!((0.0..=1.0).contains(&row.score), "score in range: {row:?}");
        // T28 bench honesty: every row note stamps the profile the
        // turn ran under (default Smart = CLI default), a bounded
        // executed-tool sequence, and the git_sha source.
        let note = row.note.clone().unwrap_or_default();
        assert!(note.contains("profile=smart"), "profile stamp: {row:?}");
        assert!(note.contains("tools="), "tools stamp: {row:?}");
        assert!(note.contains("git_src="), "git source stamp: {row:?}");
    }
    if std::env::var("PRIMECORTEX_CHROMIUM").is_err() {
        for row in rows.iter().filter(|r| r.kind == "browser") {
            assert!(
                !row.passed,
                "browser must not pass without Chromium: {row:?}"
            );
            let note = row.note.clone().unwrap_or_default();
            assert!(note.contains("unsupported"), "browser note: {row:?}");
            assert_eq!(row.steps, None, "{row:?}");
        }
    }
    // JSONL round-trip through a temp out-dir (never the checkout).
    let out = std::env::temp_dir().join(format!(
        "pc-harness-bench-test-{}-{uuid_like}",
        std::process::id(),
        uuid_like = uuid_like()
    ));
    std::fs::create_dir_all(&out).expect("mkdir out");
    let mut text = String::new();
    for row in &rows {
        text.push_str(&serde_json::to_string(row).expect("serialize"));
        text.push('\n');
    }
    std::fs::write(out.join("results.jsonl"), &text).expect("write results");
    let read_back = std::fs::read_to_string(out.join("results.jsonl")).expect("read results");
    let parsed: Vec<BenchRow> = read_back
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).expect("jsonl parses"))
        .collect();
    assert_eq!(parsed.len(), 37);
    let _ = std::fs::remove_dir_all(&out);
}

/// One-task bank whose only solution is a gated `shell.run` call
/// (T25 item 3): seeded into a fresh temp dir per run.
fn shell_bank_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-harness-approval-{}-{uuid_like}",
        std::process::id(),
        uuid_like = uuid_like()
    ));
    std::fs::create_dir_all(dir.join("seed")).expect("mkdir seed");
    std::fs::write(
        dir.join("prompt.txt"),
        "Create count.txt containing the digit 2.\n",
    )
    .expect("prompt");
    std::fs::write(
        dir.join("bank.toml"),
        "version = 1\nname = \"approval-test\"\n\n[[tasks]]\nid = \"shell-write\"\n\
         kind = \"artifact\"\nprompt = \"prompt.txt\"\nseed = \"seed\"\ntimeout_secs = 60\n\n\
         [[tasks.checks]]\ntype = \"file_exists\"\npath = \"count.txt\"\n\n\
         [[tasks.checks]]\ntype = \"file_contains\"\npath = \"count.txt\"\ntext = \"2\"\n",
    )
    .expect("toml");
    dir
}

#[tokio::test]
async fn approval_auto_runs_gated_shell_and_deny_records_denial() {
    let dir = shell_bank_dir();
    let bank = load_bank(&dir).expect("temp bank loads");
    let scripted = || -> Arc<dyn Provider> {
        Arc::new(ScriptedToolProvider::one_call(
            "shell.run",
            serde_json::json!({"command": "printf 2 > count.txt"}),
        ))
    };
    // auto: the gated call runs in the throwaway workspace, the
    // checks pass, and the row note carries approval=auto.
    let opts = primecortex_eval::RunBankOpts {
        approval: ApprovalPolicy::Auto,
        ..Default::default()
    };
    let rows = run_bank(&bank, scripted(), &opts).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].passed, "auto must pass: {rows:?}");
    let note = rows[0].note.clone().unwrap_or_default();
    assert!(note.contains("approval=auto"), "note: {note}");
    assert!(note.contains("profile=smart"), "profile stamp: {note}");
    assert!(
        note.contains("tools=shell.run"),
        "executed tools stamp: {note}"
    );
    assert!(note.contains("git_src=build"), "build git stamp: {note}");
    // deny: the gated call is denied headless, the file never
    // lands, the row fails and records the denial in its note.
    let opts = primecortex_eval::RunBankOpts {
        approval: ApprovalPolicy::Deny,
        ..Default::default()
    };
    let rows = run_bank(&bank, scripted(), &opts).await;
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].passed, "deny must fail the shell task: {rows:?}");
    let note = rows[0].note.clone().unwrap_or_default();
    assert!(
        note.contains("approval=deny") && note.contains("approval denied"),
        "denial must be recorded in the note: {note}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_glob_counts_ignore_primecortex_tree() {
    // T25 item 6: harness-internal .primecortex/ files must not
    // inflate bench glob counts.
    let dir = std::env::temp_dir().join(format!(
        "pc-glob-ignore-{}-{uuid_like}",
        std::process::id(),
        uuid_like = uuid_like()
    ));
    std::fs::create_dir_all(dir.join(".primecortex/checkpoints/s1")).expect("mkdir pc");
    std::fs::write(dir.join("keep.txt"), "keep").expect("keep");
    std::fs::write(dir.join(".primecortex/state.txt"), "internal").expect("state");
    std::fs::write(dir.join(".primecortex/checkpoints/s1/snap.txt"), "snap").expect("snap");
    let hits = primecortex_eval::collect_glob_matches(&dir, "**/*.txt");
    assert_eq!(hits, vec!["keep.txt".to_owned()], "hits: {hits:?}");
    assert!(
        primecortex_eval::collect_glob_matches(&dir, ".primecortex/**/*.txt").is_empty(),
        "explicit .primecortex patterns count nothing"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Raw HTTP GET against a started fixture server (loopback only).
fn http_get(url: &str) -> String {
    use std::io::{Read as _, Write as _};
    let rest = url.strip_prefix("http://").expect("http url");
    let (host_port, path) = rest.split_once('/').expect("url path");
    let mut stream = std::net::TcpStream::connect(host_port).expect("connect fixture");
    write!(stream, "GET /{path} HTTP/1.0\r\nHost: {host_port}\r\n\r\n").expect("write request");
    let mut body = String::new();
    stream.read_to_string(&mut body).expect("read response");
    body
}

#[test]
fn browser_tasks_serve_js_rendered_answers_outside_the_seed() {
    // T25 add-on: site/ is served (never seeded), the seed holds
    // no .html, each browser task carries tool_used(browser.),
    // and the raw served bytes contain none of the answers.
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    let answers: [(&str, &[&str]); 3] = [
        ("browser-festival-headline", &["Harbour Lights Festival"]),
        ("browser-city-population", &["Kiel", "214000"]),
        ("browser-ticket-office", &["Ticket Office Opens At Noon"]),
    ];
    for (task_id, needles) in answers {
        let task = bank
            .tasks
            .iter()
            .find(|t| t.id == task_id)
            .expect("browser task");
        assert_eq!(task.kind, TaskKind::Browser);
        assert!(
            task.site_path.is_dir(),
            "{task_id}: site/ must exist at {:?}",
            task.site_path
        );
        assert!(
            task.site_rel.ends_with("/site"),
            "{task_id}: site_rel {:?}",
            task.site_rel
        );
        // Seed holds no html anywhere below it.
        fn walk_has_html(dir: &std::path::Path) -> bool {
            std::fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten().any(|e| {
                        let p = e.path();
                        (p.is_dir() && walk_has_html(&p))
                            || p.extension()
                                .and_then(|x| x.to_str())
                                .is_some_and(|x| x == "html" || x == "htm")
                    })
                })
                .unwrap_or(false)
        }
        assert!(
            !walk_has_html(&task.seed_path),
            "{task_id}: seed must contain no .html"
        );
        // tool_used(browser.) check present on every browser task.
        assert!(
            task.checks.iter().any(|c| matches!(
                c,
                primecortex_eval::ArtifactCheck::ToolUsed { prefix } if prefix == "browser."
            )),
            "{task_id}: tool_used(browser.) check required: {:?}",
            task.checks
        );
        // Served bytes: 200, and no literal answer anywhere.
        let page = std::fs::read_dir(&task.site_path)
            .expect("site dir")
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|x| x.to_str()) == Some("html"))
            .expect("site page");
        let server = FixtureServer::start(task.site_path.clone()).expect("fixture server");
        let body =
            http_get(&server.url_for(page.file_name().expect("name").to_str().expect("utf8")));
        assert!(body.contains("200"), "{task_id}: GET must succeed: {body}");
        for needle in needles {
            assert!(
                !body.contains(needle),
                "{task_id}: served bytes must not contain the literal answer {needle:?}"
            );
        }
    }
}

#[test]
fn loader_rejects_browser_seed_with_html_and_missing_site() {
    // Browser task whose seed contains a page: the page would be
    // copied into the workspace and the task could be solved by
    // reading it — validation must fail closed.
    let make = |with_site: bool, seed_html: bool| -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pc-browser-bank-{}-{uuid_like}",
            std::process::id(),
            uuid_like = uuid_like()
        ));
        std::fs::create_dir_all(dir.join("seed")).expect("seed");
        std::fs::create_dir_all(dir.join("site")).expect("site");
        if seed_html {
            std::fs::write(dir.join("seed/page.html"), "<html>secret</html>").expect("page");
        }
        std::fs::write(dir.join("site/page.html"), "<html>served</html>").expect("site page");
        std::fs::write(dir.join("prompt.txt"), "open __BENCH_URL__\n").expect("prompt");
        let site_line = if with_site { "site = \"site\"\n" } else { "" };
        std::fs::write(
            dir.join("bank.toml"),
            format!(
                "version = 2\nname = \"bad-browser\"\n\n[[tasks]]\nid = \"b1\"\n\
                 kind = \"browser\"\nprompt = \"prompt.txt\"\nseed = \"seed\"\n{site_line}\
                 timeout_secs = 10\n\n[[tasks.checks]]\ntype = \"file_exists\"\npath = \"answer.txt\"\n"
            ),
        )
        .expect("toml");
        dir
    };
    let dir = make(true, true);
    let err = load_bank(&dir).expect_err("html in browser seed must fail");
    assert!(err.contains(".html"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
    let dir = make(false, false);
    let err = load_bank(&dir).expect_err("browser task without site must fail");
    assert!(err.contains("site"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tool_used_check_passes_and_fails_on_synthetic_traces() {
    use primecortex_eval::{ArtifactCheck, TraceInfo, evaluate_check};
    let check = ArtifactCheck::ToolUsed {
        prefix: "browser.".to_owned(),
    };
    let root = std::env::temp_dir();
    let with_browser = TraceInfo {
        tools_run: vec!["fs.read".to_owned(), "browser.open".to_owned()],
        ..Default::default()
    };
    let result = evaluate_check(&check, &root, &with_browser);
    assert!(
        result.passed,
        "browser.open satisfies tool_used: {result:?}"
    );
    assert_eq!(result.label, "tool_used:browser.");
    let without = TraceInfo {
        tools_run: vec!["fs.read".to_owned(), "web.fetch".to_owned()],
        ..Default::default()
    };
    let result = evaluate_check(&check, &root, &without);
    assert!(!result.passed, "no browser tool ran: {result:?}");
    let empty = TraceInfo::default();
    assert!(
        !evaluate_check(&check, &root, &empty).passed,
        "empty trace fails tool_used"
    );
}

/// One-task browser bank for the answer-leak validation tests
/// (F1): checks demand `Kiel` + `214000` in answer.txt; the
/// caller controls what the prompt and seed say.
fn browser_answer_bank(prompt: &str, seed_readme: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-browser-leak-{}-{uuid_like}",
        std::process::id(),
        uuid_like = uuid_like()
    ));
    std::fs::create_dir_all(dir.join("seed")).expect("seed");
    std::fs::create_dir_all(dir.join("site")).expect("site");
    std::fs::write(dir.join("seed/README.txt"), seed_readme).expect("seed readme");
    std::fs::write(dir.join("site/page.html"), "<html>served</html>").expect("site page");
    std::fs::write(dir.join("prompt.txt"), prompt).expect("prompt");
    std::fs::write(
        dir.join("bank.toml"),
        "version = 2\nname = \"leak-test\"\n\n[[tasks]]\nid = \"b1\"\n\
         kind = \"browser\"\nprompt = \"prompt.txt\"\nseed = \"seed\"\nsite = \"site\"\n\
         timeout_secs = 10\n\n[[tasks.checks]]\ntype = \"file_contains\"\npath = \"answer.txt\"\n\
         text = \"Kiel\"\n\n[[tasks.checks]]\ntype = \"file_contains\"\npath = \"answer.txt\"\n\
         text = \"214000\"\n\n[[tasks.checks]]\ntype = \"tool_used\"\nprefix = \"browser.\"\n",
    )
    .expect("toml");
    dir
}

#[test]
fn loader_rejects_browser_answer_leaked_in_prompt_or_seed() {
    // The pre-fix shipped city prompt named both answers
    // verbatim — a model could pass by echoing the prompt.
    let old_city_prompt = "Open the page at __BENCH_URL__ in the browser. Write `answer.txt` \
                           in the workspace containing the city name `Kiel` and its population \
                           figure `214000`, each on its own line.\n";
    let dir = browser_answer_bank(old_city_prompt, "clean seed\n");
    let err = load_bank(&dir).expect_err("prompt leak must fail validation");
    assert!(err.contains("answer leak"), "{err}");
    assert!(err.contains("prompt"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);

    // Grouped-digit variant of the population figure also leaks.
    let dir = browser_answer_bank(
        "Open __BENCH_URL__, read the city and population (about 214,000 people), \
         write answer.txt.\n",
        "clean seed\n",
    );
    let err = load_bank(&dir).expect_err("grouped digit leak must fail validation");
    assert!(err.contains("answer leak"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);

    // Clean prompt but the answer sits in a seed file.
    let dir = browser_answer_bank(
        "Open __BENCH_URL__ and write answer.txt from the page.\n",
        "hint: the city is Kiel\n",
    );
    let err = load_bank(&dir).expect_err("seed leak must fail validation");
    assert!(err.contains("answer leak") && err.contains("seed"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);

    // Clean prompt + clean seed loads fine.
    let dir = browser_answer_bank(
        "Open __BENCH_URL__ and write answer.txt from the page.\n",
        "clean seed\n",
    );
    assert!(load_bank(&dir).is_ok(), "clean browser bank must load");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn shipped_bank_browser_prompts_do_not_leak_answers() {
    // The whole shipped bank passes loader validation (which now
    // includes the browser answer-leak check), and no browser
    // prompt names a checked answer in any digit grouping.
    let bank = load_bank(&committed_bank()).expect("shipped bank must load");
    for task in &bank.tasks {
        if task.kind != TaskKind::Browser {
            continue;
        }
        let prompt_lower = task.prompt_text.to_lowercase();
        for check in &task.checks {
            if let primecortex_eval::ArtifactCheck::FileContains { needle, .. } = check {
                assert!(
                    !prompt_lower.contains(&needle.to_lowercase()),
                    "{}: prompt leaks answer {needle:?}",
                    task.id
                );
            }
        }
        assert!(
            !prompt_lower.contains("214,000") && !prompt_lower.contains("214.000"),
            "{}: prompt leaks grouped population figure",
            task.id
        );
    }
}
