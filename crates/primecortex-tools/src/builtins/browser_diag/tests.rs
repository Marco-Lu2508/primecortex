use super::{StderrCapture, discover_page_diag};
use crate::builtins::browser_cdp::free_port;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// Fake-chromium integration tests (shell scripts, no real browser).
// ---------------------------------------------------------------------------

#[cfg(unix)]
static FAKE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[cfg(unix)]
pub(super) fn fake_dir(tag: &str) -> std::path::PathBuf {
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
pub(super) fn write_executable(
    dir: &std::path::Path,
    name: &str,
    body: &str,
) -> std::path::PathBuf {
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
pub(super) const SANDBOX_SCRIPT: &str = "#!/bin/sh\n\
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
