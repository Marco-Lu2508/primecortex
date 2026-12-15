use super::classify::{chromium_stderr_tail, classify_chromium_stderr};
use super::probe::probe_chromium_binary;
use super::{StderrCapture, discover_page_diag};
use crate::builtins::browser_cdp::free_port;
use primecortex_types::PrimeCortexError;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn classify_names_the_sandbox_hint_verbatim() {
    let hint = classify_chromium_stderr(
        "FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] \
         No usable sandbox! Update your kernel",
    );
    assert_eq!(
        hint,
        "Chromium has no usable sandbox in this environment (typical in containers \
         without unprivileged user namespaces). Fix: enable user namespaces, or run the \
         browser as root inside the container, or set \
         PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when the container/VM itself is your \
         isolation boundary."
    );
}

#[test]
fn classify_names_the_missing_shared_library() {
    let hint = classify_chromium_stderr(
        "fakechromium: error while loading shared libraries: libfakelib.so.7: \
         cannot open shared object file: No such file or directory",
    );
    assert!(
        hint.contains("missing a system library (libfakelib.so.7)"),
        "hint must name the library: {hint}"
    );
    let unnamed = classify_chromium_stderr(
        "error while loading shared libraries:  cannot open shared object file",
    );
    assert!(
        unnamed.contains("missing a required shared library"),
        "unnamed library still gets the generic library hint: {unnamed}"
    );
}

#[test]
fn classify_covers_display_and_generic_cases() {
    for stderr in [
        "[ERROR] Missing X server or $DISPLAY",
        "Gtk-WARNING **: cannot open display: :99",
    ] {
        let hint = classify_chromium_stderr(stderr);
        assert!(
            hint.contains("could not open a display") && hint.contains("Xvfb"),
            "{stderr:?} -> {hint}"
        );
    }
    let generic = classify_chromium_stderr("some other chromium complaint");
    assert!(
        generic.contains("no specific cause was recognised"),
        "unknown stderr stays generic: {generic}"
    );
}

#[test]
fn stderr_tail_strips_controls_and_caps_at_1kib_chars() {
    let mut raw = String::from("\u{1b}[31mred\u{7} ");
    raw.push_str(&"x".repeat(5000));
    raw.push_str("\u{1b}[0mend");
    let tail = chromium_stderr_tail(&raw);
    assert!(
        tail.chars().count() <= 1024,
        "tail capped: {}",
        tail.chars().count()
    );
    assert!(!tail.contains('\u{1b}'));
    assert!(!tail.contains('\u{7}'));
    assert!(tail.ends_with("end"), "tail keeps the end: {tail:?}");
    assert_eq!(chromium_stderr_tail("clean\ntext\t"), "clean\ntext\t");
}

// ---------------------------------------------------------------------------
// Fake-chromium integration tests (shell scripts, no real browser).
// ---------------------------------------------------------------------------

#[cfg(unix)]
static FAKE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
fn fake_dir(tag: &str) -> std::path::PathBuf {
    let seq = FAKE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir().join(format!(
        "pcx5-browserdiag-{tag}-{}-{seq}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create fake dir");
    dir
}

#[cfg(unix)]
fn write_executable(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    use std::io::Write as _;
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).expect("create fake chromium");
    file.write_all(body.as_bytes())
        .expect("write fake chromium");
    file.sync_all().expect("sync fake chromium");
    drop(file);
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod fake chromium");
    }
    path
}

#[cfg(unix)]
fn spawn_fake(script: &std::path::Path, args: &[&str]) -> (std::process::Child, StderrCapture) {
    // A just-written script can briefly report ETXTBSY on some
    // filesystems; retry a few times instead of flaking the test.
    let mut last_err = None;
    for _ in 0..20 {
        match Command::new(script)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(mut child) => {
                let capture = StderrCapture::attach(&mut child);
                return (child, capture);
            }
            Err(e) => last_err = Some(e),
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!(
        "spawn fake chromium: {}",
        last_err.expect("spawn error recorded")
    );
}

#[cfg(unix)]
const SANDBOX_SCRIPT: &str = "#!/bin/sh\n\
echo 'FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] No usable sandbox! Update your kernel' >&2\n\
exit 134\n";

/// (a) Instant sandbox-fatal exit: the wait must fail fast
/// (< 2 s, not after the 12 s budget), carry the classified hint
/// and stderr tail, and leave the child reaped.
#[cfg(unix)]
#[tokio::test]
async fn sandbox_fatal_exit_fails_fast_with_hint_and_reaps_child() {
    let dir = fake_dir("sandbox");
    let script = write_executable(&dir, "fake-chromium", SANDBOX_SCRIPT);
    let (mut child, capture) = spawn_fake(&script, &[]);
    let port = free_port().await.expect("free port");
    let start = Instant::now();
    let err = discover_page_diag(
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "browser.fetch",
    )
    .await
    .expect_err("exited chromium must fail discovery");
    let elapsed = start.elapsed();
    eprintln!("SANDBOX-PROOF elapsed={elapsed:?} err={err}");
    let text = err.to_string();
    assert!(
        elapsed < Duration::from_secs(2),
        "must fail fast after exit, took {elapsed:?}"
    );
    assert!(text.contains("exited"), "names the exit: {text}");
    assert!(text.contains("134"), "names the exit status: {text}");
    assert!(
        text.contains("only when the container/VM itself is your isolation boundary"),
        "sandbox hint present: {text}"
    );
    assert!(
        text.contains("PRIMECORTEX_CHROMIUM_NO_SANDBOX=1"),
        "hint names the opt-in env var: {text}"
    );
    assert!(
        text.contains("No usable sandbox"),
        "stderr tail present: {text}"
    );
    // Reaped: a second wait returns the cached exit status at once.
    let status = child.wait().expect("child wait");
    assert_eq!(status.code(), Some(134));
    let _ = std::fs::remove_dir_all(&dir);
}

/// (b) A chromium that sleeps forever without serving: the timeout
/// error says the endpoint stayed silent, and the child is killed
/// and reaped (no zombie left behind).
#[cfg(unix)]
#[tokio::test]
async fn silent_child_times_out_with_endpoint_silent_and_is_reaped() {
    let dir = fake_dir("silent");
    let script = write_executable(&dir, "fake-chromium", "#!/bin/sh\nexec sleep 30\n");
    let (mut child, capture) = spawn_fake(&script, &[]);
    let pid = child.id();
    let port = free_port().await.expect("free port");
    let err = discover_page_diag(
        &mut child,
        &capture,
        port,
        Duration::from_secs(1),
        "browser.fetch",
    )
    .await
    .expect_err("silent chromium must hit the budget");
    let text = err.to_string();
    assert!(
        text.contains("still running, endpoint silent after 1 s"),
        "timeout wording: {text}"
    );
    // Helper killed + waited on the timeout path: wait() is instant
    // and the pid no longer exists.
    let status = child.wait().expect("already reaped by helper");
    assert!(!status.success(), "killed child is not a success: {status}");
    assert!(
        !std::path::Path::new(&format!("/proc/{pid}")).exists(),
        "no zombie/process left behind (pid {pid})"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// (c) A 1 MiB stderr flood then exit: the bounded capture drains
/// continuously (no blocked pipe, no unbounded memory) and the
/// error stays small.
#[cfg(unix)]
#[tokio::test]
async fn stderr_flood_is_capped_and_does_not_hang() {
    let dir = fake_dir("flood");
    let script = write_executable(
        &dir,
        "fake-chromium",
        "#!/bin/sh\nhead -c 1048576 /dev/zero >&2\necho FLOOD-END >&2\nexit 5\n",
    );
    let (mut child, capture) = spawn_fake(&script, &[]);
    let port = free_port().await.expect("free port");
    let start = Instant::now();
    let err = discover_page_diag(
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "browser.fetch",
    )
    .await
    .expect_err("flooding chromium exits without serving");
    let elapsed = start.elapsed();
    eprintln!(
        "FLOOD-PROOF elapsed={elapsed:?} err_len={}",
        err.to_string().len()
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "flood must not hang discovery, took {elapsed:?}"
    );
    assert!(
        capture.buffered_len() <= 8 * 1024,
        "capture buffer capped, holds {} bytes",
        capture.buffered_len()
    );
    let text = err.to_string();
    assert!(
        text.len() < 4096,
        "error message bounded: {} bytes",
        text.len()
    );
    assert!(
        text.contains("FLOOD-END"),
        "tail keeps the last line: {text}"
    );
    assert_eq!(child.wait().expect("child wait").code(), Some(5));
    let _ = std::fs::remove_dir_all(&dir);
}

/// (d) Shared-library loader failure: the hint names the library.
#[cfg(unix)]
#[tokio::test]
async fn shared_library_failure_names_the_library() {
    let dir = fake_dir("sharedlib");
    let script = write_executable(
        &dir,
        "fake-chromium",
        "#!/bin/sh\n\
         echo 'fakechromium: error while loading shared libraries: libfakelib.so.7: cannot open shared object file: No such file or directory' >&2\n\
         exit 127\n",
    );
    let (mut child, capture) = spawn_fake(&script, &[]);
    let port = free_port().await.expect("free port");
    let err = discover_page_diag(
        &mut child,
        &capture,
        port,
        Duration::from_secs(12),
        "browser.fetch",
    )
    .await
    .expect_err("loader failure must fail discovery");
    let text = err.to_string();
    assert!(text.contains("127"), "exit status named: {text}");
    assert!(
        text.contains("missing a system library (libfakelib.so.7)"),
        "library named in hint: {text}"
    );
    assert_eq!(child.wait().expect("child wait").code(), Some(127));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Doctor probe against fake (a): classified sandbox hint, fast,
/// no `--no-sandbox` auto-added by the probe.
#[cfg(unix)]
#[tokio::test]
async fn doctor_probe_reports_sandbox_hint_fast() {
    let dir = fake_dir("doctor-sandbox");
    let script = write_executable(&dir, "fake-chromium", SANDBOX_SCRIPT);
    let start = Instant::now();
    let err = probe_chromium_binary(&script, Duration::from_secs(10))
        .await
        .expect_err("sandbox-fatal fake must fail the doctor probe");
    let elapsed = start.elapsed();
    eprintln!("DOCTOR-SANDBOX-PROOF elapsed={elapsed:?} err={err}");
    assert!(
        elapsed < Duration::from_secs(5),
        "probe fails fast: {elapsed:?}"
    );
    assert!(
        matches!(err, PrimeCortexError::Tool(_)),
        "probe failure is a tool-classified error: {err:?}"
    );
    let text = err.to_string();
    assert!(
        text.contains("only when the container/VM itself is your isolation boundary"),
        "doctor shows the classified hint: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// Doctor probe against a fake that serves `/json/version` on the
/// port it was given in argv: ok with a small latency.
#[cfg(unix)]
#[tokio::test]
async fn doctor_probe_serves_version_ok() {
    let dir = fake_dir("doctor-serving");
    std::fs::write(
        dir.join("version_server.py"),
        "import sys\n\
         from http.server import BaseHTTPRequestHandler, HTTPServer\n\
         port = int(sys.argv[1])\n\
         class Handler(BaseHTTPRequestHandler):\n\
         \x20   def do_GET(self):\n\
         \x20       body = b'{\"Browser\": \"FakeChromium\", \"Protocol-Version\": \"1.3\"}'\n\
         \x20       self.send_response(200)\n\
         \x20       self.send_header('Content-Type', 'application/json')\n\
         \x20       self.send_header('Content-Length', str(len(body)))\n\
         \x20       self.end_headers()\n\
         \x20       self.wfile.write(body)\n\
         \x20   def log_message(self, *args):\n\
         \x20       pass\n\
         HTTPServer(('127.0.0.1', port), Handler).serve_forever()\n",
    )
    .expect("write version server");
    let script = write_executable(
        &dir,
        "fake-chromium",
        "#!/bin/sh\n\
         for a in \"$@\"; do case \"$a\" in --remote-debugging-port=*) port=\"${a#--remote-debugging-port=}\";; esac; done\n\
         exec python3 \"$(dirname \"$0\")/version_server.py\" \"$port\"\n",
    );
    let elapsed = probe_chromium_binary(&script, Duration::from_secs(10))
        .await
        .expect("serving fake must pass the doctor probe");
    assert!(
        elapsed < Duration::from_secs(10),
        "probe answered within budget: {elapsed:?}"
    );
    eprintln!("DOCTOR-OK-PROOF elapsed={elapsed:?}");
    let _ = std::fs::remove_dir_all(&dir);
}
