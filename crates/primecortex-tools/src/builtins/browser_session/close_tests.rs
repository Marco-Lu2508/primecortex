//! T28 F3 close-path tests: registry closes must reap the
//! Chromium (fake `sleep`) child tree and remove the ephemeral
//! profile dir — even while the test still holds an `Arc` clone
//! of the session (the leak shape: the global table was never
//! drained at run/bench/server end, and the old sync close only
//! removed the table entry, leaving the session alive behind
//! other clones). No real Chromium: fake CDP websocket + `sleep`.
use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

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
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_pid(_pid: u32) {}

/// Fake CDP server: accepts websockets and holds them open.
pub(super) async fn spawn_fake_cdp() -> String {
    use futures::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake cdp");
    let addr = listener.local_addr().expect("fake cdp addr");
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await {
                    while let Some(Ok(_)) = ws.next().await {}
                    let _ = ws.close(None).await;
                }
            });
        }
    });
    format!("ws://{addr}/devtools/page/fake")
}

fn temp_profile(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pc-f3-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir ephemeral profile");
    std::fs::write(dir.join("marker.txt"), "profile").expect("marker");
    dir
}

#[tokio::test]
async fn close_all_reaps_child_and_removes_ephemeral_dir() {
    let _guard = fake_shared_lock().lock().await;
    let ws_url = spawn_fake_cdp().await;
    let key = uniq("f3-close-all");
    let dir = temp_profile(&key);
    plant_fake_session(&key, &ws_url, Some(dir.clone()))
        .await
        .expect("plant fake session");
    let arc = lookup_web_browser(&key).expect("lookup planted");
    let pid = arc.lock().await.child.as_ref().expect("child").id();
    assert!(dir.exists(), "ephemeral dir exists before close");

    close_all_browser_sessions().await;

    let child_alive = pid_alive(pid);
    let dir_exists = dir.exists();
    if child_alive {
        kill_pid(pid);
    }
    assert!(!child_alive, "close_all must reap child pid {pid}");
    assert!(!dir_exists, "close_all must remove ephemeral dir {dir:?}");
    assert!(
        !close_browser_session(&key).await,
        "second close finds nothing (idempotent)"
    );
}

#[tokio::test]
async fn web_browser_close_shuts_down_even_while_arc_is_held() {
    let _guard = fake_shared_lock().lock().await;
    let ws_url = spawn_fake_cdp().await;
    let key = uniq("f3-web-close");
    let dir = temp_profile(&key);
    plant_fake_session(&key, &ws_url, Some(dir.clone()))
        .await
        .expect("plant fake session");
    // Hold a clone across the close: the old remove-only close
    // left the session alive (and its Chromium running) behind
    // this clone. The fixed close shuts it down under the lock.
    let arc = lookup_web_browser(&key).expect("lookup planted");
    let pid = arc.lock().await.child.as_ref().expect("child").id();

    assert!(
        web_browser_close(&key).expect("close"),
        "session was registered"
    );

    let child_alive = pid_alive(pid);
    let dir_exists = dir.exists();
    if child_alive {
        kill_pid(pid);
    }
    assert!(
        !child_alive,
        "web_browser_close must kill child pid {pid} despite the held Arc"
    );
    assert!(!dir_exists, "web_browser_close must remove {dir:?}");
    drop(arc);
}

#[cfg(unix)]
#[tokio::test]
async fn close_kills_the_whole_process_group_tree() {
    let _guard = fake_shared_lock().lock().await;
    let ws_url = spawn_fake_cdp().await;
    let key = uniq("f3-group");
    plant_fake_session(&key, &ws_url, None)
        .await
        .expect("plant fake session");
    let arc = lookup_web_browser(&key).expect("lookup planted");

    // Replace the planted `sleep` child with a grouped shell that
    // spawns a grandchild `sleep` (the Chromium-tree shape: leader
    // plus children). Grouped spawn mirrors the launch sites.
    let pidfile = std::env::temp_dir().join(format!("pc-f3-gpid-{key}.txt"));
    let _ = std::fs::remove_file(&pidfile);
    let script = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
    let mut cmd = std::process::Command::new("sh");
    cmd.args(["-c", &script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_process_group(&mut cmd);
    let grouped_child = cmd.spawn().expect("spawn grouped shell");
    {
        let mut sess = arc.lock().await;
        let mut old = sess.child.replace(grouped_child).expect("child");
        let _ = old.kill();
        let _ = old.wait();
    }
    let mut grandchild_pid: u32 = 0;
    for _ in 0..100 {
        if let Ok(text) = std::fs::read_to_string(&pidfile)
            && let Ok(pid) = text.trim().parse::<u32>()
        {
            grandchild_pid = pid;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(grandchild_pid > 1, "grandchild pid learned from pidfile");
    assert!(pid_alive(grandchild_pid), "grandchild alive before close");

    assert!(close_browser_session(&key).await, "session closed");

    let mut alive = true;
    for _ in 0..40 {
        alive = pid_alive(grandchild_pid);
        if !alive {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if alive {
        kill_pid(grandchild_pid);
    }
    let _ = std::fs::remove_file(&pidfile);
    assert!(
        !alive,
        "stop must kill the process GROUP (grandchild {grandchild_pid} survived a leader-only kill)"
    );
    drop(arc);
}
