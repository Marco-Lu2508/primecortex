//! T29 browser-cleanup tests for the long-lived commands: after
//! `repl` ends and after `daemon run` stops, a planted fake browser
//! session (fake CDP websocket + `sleep` child, no real Chromium)
//! must be gone — child reaped, ephemeral profile dir removed.
//! The guard under test is the `BrowserCleanupGuard` each command
//! holds for its whole lifetime (T28 F3 mechanism, T29 extended).

use super::{cmd_daemon, cmd_repl};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn uniq(tag: &str) -> String {
    format!(
        "{tag}-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    )
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
}

#[cfg(not(unix))]
fn pid_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_pid(_pid: u32) {}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pc-t29-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir temp dir");
    dir
}

fn temp_profile(key: &str) -> PathBuf {
    let dir = temp_dir(key);
    std::fs::write(dir.join("marker.txt"), "profile").expect("marker");
    dir
}

async fn assert_reaped(pid: u32, profile: &PathBuf) {
    // Cleanup is synchronous on the guard-drop path; allow a short
    // settle window for the kernel to drop the /proc entry.
    let mut alive = true;
    for _ in 0..40 {
        alive = pid_alive(pid);
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let dir_exists = profile.exists();
    if alive {
        kill_pid(pid);
    }
    assert!(
        !alive,
        "fake browser child pid {pid} still alive after command end"
    );
    assert!(
        !dir_exists,
        "ephemeral profile dir {profile:?} still exists"
    );
}

/// `repl` with EOF stdin ends immediately; its browser guard must
/// close every session registered during the command. (Cargo test
/// provides EOF stdin; when stdin is a live terminal the read blocks
/// and this test would hang — run it non-interactively, as CI does.)
#[tokio::test(flavor = "multi_thread")]
async fn repl_end_closes_browser_sessions() {
    let _lock = primecortex_tools::fake_shared_lock_for_tests().lock().await;
    let key = uniq("repl");
    let profile = temp_profile(&key);
    let pid = primecortex_tools::plant_fake_browser_for_tests(&key, Some(profile.clone()))
        .await
        .expect("plant fake browser");
    assert!(pid_alive(pid), "fake child alive before repl");
    assert!(profile.exists(), "profile dir exists before repl");

    let data = temp_dir(&format!("{key}-data"));
    let args = vec![
        "--fake".to_owned(),
        "--data-dir".to_owned(),
        data.to_string_lossy().into_owned(),
    ];
    let result = tokio::time::timeout(Duration::from_secs(60), cmd_repl(&args)).await;
    let _ = std::fs::remove_dir_all(&data);
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => panic!("cmd_repl failed: {e}"),
        Err(_) => panic!("cmd_repl timed out (stdin must be EOF in tests)"),
    }
    assert_reaped(pid, &profile).await;
}

/// `daemon run` stops when its pid file disappears; at loop end its
/// browser guard (+ explicit close) must reap every session.
#[tokio::test(flavor = "multi_thread")]
async fn daemon_run_end_closes_browser_sessions() {
    let _lock = primecortex_tools::fake_shared_lock_for_tests().lock().await;
    let key = uniq("daemon");
    let profile = temp_profile(&key);
    let pid = primecortex_tools::plant_fake_browser_for_tests(&key, Some(profile.clone()))
        .await
        .expect("plant fake browser");
    assert!(pid_alive(pid), "fake child alive before daemon run");

    let data = temp_dir(&format!("{key}-data"));
    let args = vec![
        "run".to_owned(),
        "--fake".to_owned(),
        "--interval".to_owned(),
        "1".to_owned(),
        "--data-dir".to_owned(),
        data.to_string_lossy().into_owned(),
    ];
    let handle = tokio::spawn(async move { cmd_daemon(&args).await });
    // Wait for the loop's pid file, then remove it: the documented
    // external stop signal for `daemon run`.
    let pid_file = data.join("daemon.pid");
    let mut seen = false;
    for _ in 0..200 {
        if pid_file.exists() {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(seen, "daemon run wrote its pid file");
    let _ = std::fs::remove_file(&pid_file);
    let joined = tokio::time::timeout(Duration::from_secs(30), handle).await;
    let _ = std::fs::remove_dir_all(&data);
    match joined {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(e))) => panic!("cmd_daemon run failed: {e}"),
        Ok(Err(e)) => panic!("daemon task failed to join: {e}"),
        Err(_) => panic!("daemon run did not stop after pid file removal"),
    }
    assert_reaped(pid, &profile).await;
}
