// T29 lint policy: integration-test file; expect/unwrap in helpers is the test diagnostic.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! T30 v3 tests: all-kinds answer-leak gate (red/green),
//! `serve_task_fixtures` POST/delay/per-seed-code behaviour,
//! code-task pristine tamper-proofing, and the learning-track
//! plumbing (lesson visible under persist, absent under fresh).
//! Loopback fixtures + scripted providers only.

use primecortex_eval::harness_bench::{
    HarnessBank, RunBankOpts, confirmation_code, load_bank, render_learning_summary, run_bank,
    run_bank_learning, serve_task_fixtures,
};
use primecortex_memory::lessons::{Lesson, LessonProvenance};
use primecortex_provider::Provider;
use primecortex_provider::fake::{FakeProvider, ScriptedToolProvider};
use std::io::{Read as _, Write as _};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

fn committed_bank() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../bench/taskbank")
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

fn temp_bank(name: &str, toml: &str, files: &[(&str, &str)]) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-{name}-{}-{uuid}",
        std::process::id(),
        uuid = uuid_like()
    ));
    std::fs::create_dir_all(dir.join("seed")).expect("seed dir");
    for (rel, text) in files {
        let path = dir.join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("mkdir");
        }
        std::fs::write(&path, text).expect("write fixture");
    }
    std::fs::write(dir.join("bank.toml"), toml).expect("bank.toml");
    dir
}

/// One shell task demanding `7341` in out.txt; the caller picks
/// the prompt and whether the check is allow-listed.
fn leak_shell_bank(prompt: &str, allow: bool) -> PathBuf {
    let allow_line = if allow {
        "allow_in_prompt = true\n"
    } else {
        ""
    };
    temp_bank(
        "leak-shell",
        &format!(
            "version = 3\nname = \"leak-shell\"\n\n[[tasks]]\nid = \"s1\"\n\
             kind = \"shell\"\nprompt = \"prompt.txt\"\nseed = \"seed\"\n\
             timeout_secs = 10\n\n[[tasks.checks]]\ntype = \"file_contains\"\n\
             path = \"out.txt\"\ntext = \"7341\"\n{allow_line}"
        ),
        &[("prompt.txt", prompt), ("seed/.keep", "")],
    )
}

#[test]
fn leak_gate_red_green_for_shell_kind() {
    // RED: the digit answer stated in the prompt (the v2
    // "there are 2" pattern, at leak-detectable length).
    let dir = leak_shell_bank(
        "Count the files (there are 7341) and write out.txt.\n",
        false,
    );
    let err = load_bank(&dir).expect_err("leaked digit answer must fail");
    assert!(err.contains("answer leak"), "{err}");
    assert!(err.contains("prompt"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);

    // GREEN: same check, clean prompt.
    let dir = leak_shell_bank("Count the files and write the number to out.txt.\n", false);
    assert!(load_bank(&dir).is_ok(), "clean shell bank must load");
    let _ = std::fs::remove_dir_all(&dir);

    // GREEN with the explicit exemption (instructional literal).
    let dir = leak_shell_bank("Write the year 7341 to out.txt.\n", true);
    assert!(load_bank(&dir).is_ok(), "allow_in_prompt must exempt");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn leak_gate_normalizes_case_and_whitespace() {
    // RED via whitespace drift: the answer phrase split across
    // lines with extra spaces still matches after normalization.
    let dir = temp_bank(
        "leak-ws",
        "version = 3\nname = \"leak-ws\"\n\n[[tasks]]\nid = \"s1\"\n\
         kind = \"shell\"\nprompt = \"prompt.txt\"\nseed = \"seed\"\n\
         timeout_secs = 10\n\n[[tasks.checks]]\ntype = \"file_contains\"\n\
         path = \"out.txt\"\ntext = \"river flows north\"\n",
        &[
            (
                "prompt.txt",
                "Summarise it; the key phrase is river   flows\nnorth.\n",
            ),
            ("seed/.keep", ""),
        ],
    );
    let err = load_bank(&dir).expect_err("whitespace-drift leak must fail");
    assert!(err.contains("answer leak"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Raw HTTP exchange against a fixture URL (loopback only).
fn http_exchange(url: &str, method: &str, body: Option<&str>) -> String {
    let rest = url.strip_prefix("http://").expect("http url");
    let (host_port, path) = rest.split_once('/').expect("url path");
    let mut stream = std::net::TcpStream::connect(host_port).expect("connect fixture");
    match body {
        Some(b) => write!(
            stream,
            "{method} /{path} HTTP/1.0\r\nHost: {host_port}\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{b}",
            b.len()
        )
        .expect("write request"),
        None => write!(
            stream,
            "{method} /{path} HTTP/1.0\r\nHost: {host_port}\r\n\r\n"
        )
        .expect("write request"),
    }
    let mut out = String::new();
    stream.read_to_string(&mut out).expect("read response");
    out
}

#[test]
fn serve_fixtures_post_delay_and_per_seed_codes() {
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    // POST route: required fields + per-seed code in the template.
    let (server, _url) =
        serve_task_fixtures(&bank, "browser-form-reserve", 0, 7).expect("serve form task");
    // The form posts to /reserve (absolute action), not the entry page.
    let reserve_url = format!("{}{}", server.origin(), "/reserve");
    let ok = http_exchange(&reserve_url, "POST", Some("name=Demo+Visitor&seat=A7"));
    assert!(ok.contains("200"), "valid POST must succeed: {ok}");
    assert!(
        ok.contains(&confirmation_code(7)),
        "seed-7 code expected: {ok}"
    );
    assert!(ok.contains("Demo Visitor"), "field echo expected: {ok}");
    let missing = http_exchange(&reserve_url, "POST", Some("name=Demo+Visitor"));
    assert!(missing.contains("400"), "missing field must 400: {missing}");
    assert!(missing.contains("seat"), "400 names the field: {missing}");
    server.stop();

    // A different seed derives a different code.
    let (server2, _url2) =
        serve_task_fixtures(&bank, "browser-form-reserve", 0, 8).expect("serve again");
    let reserve2 = format!("{}{}", server2.origin(), "/reserve");
    let other = http_exchange(&reserve2, "POST", Some("name=X&seat=A7"));
    assert!(
        other.contains(&confirmation_code(8)),
        "seed-8 code: {other}"
    );
    assert!(
        !other.contains(&confirmation_code(7)),
        "seed-7 code must not leak into seed-8 response: {other}"
    );
    server2.stop();

    // Declared delay: the slow page takes >= 1.5 s to answer.
    let (slow, slow_url) =
        serve_task_fixtures(&bank, "browser-slow-notice", 0, 0).expect("serve slow task");
    let started = Instant::now();
    let resp = http_exchange(&slow_url, "GET", None);
    let elapsed = started.elapsed();
    assert!(resp.contains("200"), "slow page must serve: {resp}");
    assert!(
        elapsed.as_millis() >= 1500,
        "delayed page answered too fast: {elapsed:?}"
    );
    slow.stop();

    // Unknown task / task without a site dir fail closed.
    assert!(serve_task_fixtures(&bank, "no-such-task", 0, 0).is_err());
    assert!(serve_task_fixtures(&bank, "write-greeting", 0, 0).is_err());
}

#[test]
fn v3_browser_answers_absent_from_served_bytes() {
    // The encoded answers must not appear literally in the bytes
    // the fixture server hands out (JS renders them after load).
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    for (task_id, rel, needle) in [
        ("browser-archive-ledger", "page3.html", "Shelf K-417"),
        (
            "browser-slow-notice",
            "slow.html",
            "Slow Post Arrives At Dawn",
        ),
        (
            "browser-consent-notice",
            "index.html",
            "Consent Wall Lifted At Six",
        ),
        (
            "browser-iframe-note",
            "inner.html",
            "Frame Note From Cellar",
        ),
    ] {
        let (server, _url) =
            serve_task_fixtures(&bank, task_id, 0, 0).expect("serve v3 browser task");
        let body = http_exchange(&server.url_for(rel), "GET", None);
        assert!(body.contains("200"), "{task_id}: GET must succeed");
        assert!(
            !body.contains(needle),
            "{task_id}: served bytes contain the literal answer {needle:?}"
        );
        server.stop();
    }
}
/// The committed `code-fix-clamp` task alone in a bank view.
fn clamp_bank() -> HarnessBank {
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    let task = bank
        .tasks
        .into_iter()
        .find(|t| t.id == "code-fix-clamp")
        .expect("clamp task");
    HarnessBank {
        version: 3,
        name: "clamp-only".to_owned(),
        root: committed_bank(),
        tasks: vec![task],
    }
}

#[tokio::test]
async fn code_task_pristine_tests_cannot_be_tampered() {
    let bank = clamp_bank();
    // Tamper-only agent: replaces the tests with an always-pass
    // stub and never fixes clamp.py. Pristine restore must
    // resurrect the real tests, so the run FAILS.
    let tamper: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
        "shell.run",
        serde_json::json!({
            "command": "printf 'import unittest\\nclass T(unittest.TestCase):\\n    def test_ok(self):\\n        self.assertTrue(True)\\n' > tests/test_clamp.py"
        }),
    ));
    let rows = run_bank(&bank, tamper, &Default::default()).await;
    assert_eq!(rows.len(), 1);
    assert!(
        !rows[0].passed,
        "tampered tests must not pass (pristine restore): {rows:?}"
    );

    // Honest-fix agent: writes a correct clamp; pristine tests pass.
    let fix: Arc<dyn Provider> = Arc::new(ScriptedToolProvider::one_call(
        "shell.run",
        serde_json::json!({
            "command": "printf 'def clamp(value, lo, hi):\\n    return max(lo, min(hi, value))\\n' > clamp.py"
        }),
    ));
    let rows = run_bank(&bank, fix, &Default::default()).await;
    assert_eq!(rows.len(), 1);
    assert!(rows[0].passed, "honest fix must pass: {rows:?}");
}

/// Provider that records every request (debug form) and answers
/// with plain text — the fake arm of the learning plumbing test.
struct RecordingProvider {
    inner: FakeProvider,
    seen: Arc<Mutex<Vec<String>>>,
}

#[async_trait::async_trait]
impl Provider for RecordingProvider {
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
        let text = format!("{req:?}");
        if let Ok(mut guard) = self.seen.lock() {
            guard.push(text);
        }
        self.inner.stream(req).await
    }
}

const PLUMB_LESSON: &str = "PLUMB-LESSON: run ./ci/test.sh --fast for this project";

/// Two-instance shell family bank for the learning tests.
fn learning_bank() -> PathBuf {
    let task = |id: &str, instance: u64, word: &str| {
        format!(
            "[[tasks]]\nid = \"{id}\"\nkind = \"shell\"\nprompt = \"tasks/{id}/prompt.txt\"\n\
             seed = \"tasks/{id}/seed\"\nfamily = \"plumb\"\ninstance = {instance}\n\
             timeout_secs = 30\n\n[[tasks.checks]]\ntype = \"file_exists\"\npath = \"out.txt\"\n\n\
             [[tasks.checks]]\ntype = \"file_contains\"\npath = \"out.txt\"\ntext = \"{word}\"\n"
        )
    };
    temp_bank(
        "learning-plumb",
        &format!(
            "version = 3\nname = \"learning-plumb\"\n\n{}{}",
            task("plumb-1", 1, "one"),
            task("plumb-2", 2, "two")
        ),
        &[
            (
                "tasks/plumb-1/prompt.txt",
                "Write `out.txt` in the workspace now.\n",
            ),
            ("tasks/plumb-1/seed/.keep", ""),
            (
                "tasks/plumb-2/prompt.txt",
                "Write `out.txt` in the workspace now.\n",
            ),
            ("tasks/plumb-2/seed/.keep", ""),
        ],
    )
}

#[tokio::test]
async fn learning_lesson_visible_under_persist_absent_under_fresh() {
    let dir = learning_bank();
    let bank = load_bank(&dir).expect("learning bank loads");
    let persist_dir = dir.join("persist-data");
    let fresh_dir = dir.join("fresh-data");
    let instance2 = bank
        .tasks
        .iter()
        .find(|t| t.id == "plumb-2")
        .expect("instance 2")
        .clone();
    let single = HarnessBank {
        tasks: vec![instance2],
        ..bank.clone()
    };

    // Instance 1 runs against the persist dir (no lesson yet)…
    let p1: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let opts1 = RunBankOpts {
        data_dir: Some(persist_dir.clone()),
        ..Default::default()
    };
    let _ = run_bank(&single, p1, &opts1).await;
    // …then the lesson instance 1's learning produced is written
    // through the same store API the post-turn pass uses.
    {
        let store =
            primecortex_memory::MemoryStore::open(persist_dir.join("memory.db")).expect("open");
        let mut lesson = Lesson::new(
            PLUMB_LESSON,
            LessonProvenance::verified("plumb-test", "plumb-1", 1_700_000_000),
        );
        // Mirror the core lesson-injection tests: scoped to the
        // prompt-named path and graduated off probation by 20
        // followed+passed injections (the store forces probation
        // on insert; graduation is the production path). Force
        // additionally bypasses the stale-scope gate: in a fresh
        // bench workspace the scoped output file does not exist
        // yet at turn start, which the non-force path reads as a
        // stale scope (the pilot placebo precedent).
        lesson.scope_glob = "out.txt".to_owned();
        lesson.force = true;
        let id = store.upsert_lesson(&lesson).expect("upsert lesson");
        for _ in 0..20 {
            store.record_injection(&id, true, true).expect("graduate");
        }
    }

    // Instance 2 under persist: the lesson is in the request.
    let seen_persist = Arc::new(Mutex::new(Vec::new()));
    let rec_persist: Arc<dyn Provider> = Arc::new(RecordingProvider {
        inner: FakeProvider::text_only("ready"),
        seen: Arc::clone(&seen_persist),
    });
    let opts_p = RunBankOpts {
        data_dir: Some(persist_dir.clone()),
        ..Default::default()
    };
    let _ = run_bank(&single, rec_persist, &opts_p).await;
    let joined_persist = seen_persist.lock().expect("lock").join("\n");
    assert!(
        joined_persist.contains("PLUMB-LESSON"),
        "persist arm must inject the instance-1 lesson: {joined_persist}"
    );

    // Instance 2 under a fresh dir: no lesson in the request.
    let seen_fresh = Arc::new(Mutex::new(Vec::new()));
    let rec_fresh: Arc<dyn Provider> = Arc::new(RecordingProvider {
        inner: FakeProvider::text_only("ready"),
        seen: Arc::clone(&seen_fresh),
    });
    let opts_f = RunBankOpts {
        data_dir: Some(fresh_dir),
        ..Default::default()
    };
    let _ = run_bank(&single, rec_fresh, &opts_f).await;
    let joined_fresh = seen_fresh.lock().expect("lock").join("\n");
    assert!(
        !joined_fresh.contains("PLUMB-LESSON"),
        "fresh arm must not see the lesson: {joined_fresh}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn learning_track_rows_and_summary() {
    let dir = learning_bank();
    let bank = load_bank(&dir).expect("learning bank loads");
    let provider: Arc<dyn Provider> = Arc::new(FakeProvider::text_only("ready"));
    let rows = run_bank_learning(&bank, provider, &Default::default()).await;
    assert_eq!(rows.len(), 4, "2 arms x 2 instances: {rows:?}");
    for row in &rows {
        assert!(row.arm == "persist" || row.arm == "fresh", "{row:?}");
        let note = row.note.clone().unwrap_or_default();
        assert!(note.contains("family=plumb"), "{note}");
        assert!(note.contains("instance="), "{note}");
        assert!(note.contains("lessons+"), "{note}");
        assert!(note.contains("arm_mode=fake"), "{note}");
    }
    let summary = render_learning_summary(&rows);
    assert!(summary.contains("plumb"), "{summary}");
    assert!(summary.contains("Learning effect"), "{summary}");
    assert!(summary.contains("| persist | 1 |"), "{summary}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn random_code_server_issues_unknowable_code_and_caps_body() {
    // PROV-23 + PROV-15 regression.
    let bank = load_bank(&committed_bank()).expect("committed bank loads");
    let task = bank
        .tasks
        .iter()
        .find(|t| t.id == "browser-form-reserve")
        .expect("form task");
    let server = primecortex_eval::FixtureServer::start_with_random_code(task.site_path.clone(), 0)
        .expect("random-code server");
    let code = server.confirmation_code().to_owned();
    assert!(code.starts_with("BNCH"), "code shape: {code}");
    assert_eq!(code.len(), 12, "BNCH + 8 digits: {code}");
    // SAFETY-UTF8: `code` is `BNCH` + digits (ASCII); `strip_prefix`
    // keeps the parse boundary-safe (no `code[4..]` slice).
    let digits = code.strip_prefix("BNCH").unwrap_or("");
    assert!(digits.chars().all(|c| c.is_ascii_digit()), "{code}");
    for seed in [0u64, 1, 7, 42] {
        assert_ne!(
            code,
            confirmation_code(seed),
            "random code must not equal the public seed-{seed} derivation"
        );
    }
    let reserve_url = format!("{}/reserve", server.origin());
    let ok = http_exchange(&reserve_url, "POST", Some("name=Demo+Visitor&seat=A7"));
    assert!(ok.contains(&code), "issued code expected in response: {ok}");
    let big = "x".repeat(2 * 1024 * 1024);
    let oversize = http_exchange(&reserve_url, "POST", Some(&big));
    assert!(
        oversize.contains("413"),
        "oversize body must 413: {}",
        primecortex_types::text::truncate_bytes(&oversize, 120)
    );
    server.stop();
}
