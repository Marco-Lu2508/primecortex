use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static N: AtomicU64 = AtomicU64::new(0);

fn temp_cwd(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "pc-pty-{}-{tag}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.canonicalize().expect("canonical temp dir")
}

fn ctx(cwd: &std::path::Path, session: &str) -> ToolContext {
    ToolContext {
        cwd: cwd.to_string_lossy().into_owned(),
        session_id: session.to_owned(),
    }
}

/// Poll `shell.read` until `needle` appears in the accumulated output
/// (interactive shells echo input and print prompts asynchronously).
async fn read_until(
    tool: &ShellReadTool,
    context: &ToolContext,
    session: &str,
    needle: &str,
    budget_ms: u64,
) -> String {
    let mut acc = String::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(budget_ms);
    while std::time::Instant::now() < deadline {
        let out = tool
            .run(
                context,
                serde_json::json!({"session": session, "wait_ms": 300}),
            )
            .await
            .expect("shell.read must succeed");
        if let Some(chunk) = out.content["output"].as_str() {
            acc.push_str(chunk);
        }
        if acc.contains(needle) {
            return acc;
        }
        if out.content["exited"].as_bool().unwrap_or(false) {
            break;
        }
    }
    acc
}

#[tokio::test]
async fn interactive_echo_pwd_cd_and_exit() {
    let dir = temp_cwd("flow");
    std::fs::create_dir_all(dir.join("sub")).expect("fixture subdir");
    let context = ctx(&dir, "pty-flow");
    let open = ShellOpenTool;
    let write = ShellWriteTool;
    let read = ShellReadTool;
    let kill = ShellKillTool;

    let out = open
        .run(&context, serde_json::json!({"session": "pty-flow"}))
        .await
        .expect("shell.open must succeed");
    assert_eq!(out.content["session"], serde_json::json!("pty-flow"));
    assert_eq!(out.content["cwd"], serde_json::json!("."));

    // echo round-trips through the PTY (input echo + command output).
    let out = write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "echo hello-pty\n"}),
        )
        .await
        .expect("shell.write echo");
    assert_eq!(out.content["written_bytes"], serde_json::json!(15));
    let seen = read_until(&read, &context, "pty-flow", "hello-pty", 5_000).await;
    assert!(seen.contains("hello-pty"), "echo via PTY, got: {seen:?}");

    // pwd shows the confined workspace; cd persists across writes.
    write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "pwd\n"}),
        )
        .await
        .expect("write pwd");
    let expected = dir.to_string_lossy().into_owned();
    let seen = read_until(&read, &context, "pty-flow", &expected, 5_000).await;
    assert!(seen.contains(&expected), "pwd in workspace, got: {seen:?}");

    write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "cd sub\n"}),
        )
        .await
        .expect("write cd");
    let _ = read_until(&read, &context, "pty-flow", "sub", 3_000).await;
    write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "pwd\n"}),
        )
        .await
        .expect("write pwd2");
    let sub_path = dir.join("sub").to_string_lossy().into_owned();
    let seen = read_until(&read, &context, "pty-flow", &sub_path, 5_000).await;
    assert!(seen.contains(&sub_path), "cd persisted, got: {seen:?}");

    // exit ends the shell; read reports exited + exit code 0.
    write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "exit\n"}),
        )
        .await
        .expect("write exit");
    let mut exited = false;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline && !exited {
        let out = read
            .run(
                &context,
                serde_json::json!({"session": "pty-flow", "wait_ms": 300}),
            )
            .await
            .expect("read after exit");
        exited = out.content["exited"].as_bool().unwrap_or(false);
        if exited {
            assert_eq!(out.content["exit_code"], serde_json::json!(0));
        }
    }
    assert!(exited, "shell must report exited after `exit`");

    // Writing to an exited session fails honestly.
    let err = write
        .run(
            &context,
            serde_json::json!({"session": "pty-flow", "input": "echo nope\n"}),
        )
        .await
        .expect_err("write to exited shell must fail");
    assert!(format!("{err}").contains("already exited"), "got: {err}");

    // Kill removes the session; a second kill/read is NotFound.
    let out = kill
        .run(&context, serde_json::json!({"session": "pty-flow"}))
        .await
        .expect("kill exited session is fine (idempotent reap)");
    assert_eq!(out.content["killed"], serde_json::json!(true));
    let err = read
        .run(&context, serde_json::json!({"session": "pty-flow"}))
        .await
        .expect_err("read after kill must fail");
    assert!(matches!(err, PrimeCortexError::NotFound(_)), "got: {err:?}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn kill_terminates_live_shell_without_zombie() {
    let dir = temp_cwd("kill");
    let context = ctx(&dir, "pty-kill");
    let open = ShellOpenTool;
    let write = ShellWriteTool;
    let read = ShellReadTool;
    let kill = ShellKillTool;

    open.run(&context, serde_json::json!({"session": "pty-kill"}))
        .await
        .expect("open");
    write
        .run(
            &context,
            serde_json::json!({"session": "pty-kill", "input": "sleep 60\n"}),
        )
        .await
        .expect("write sleep");
    let start = std::time::Instant::now();
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        kill.run(&context, serde_json::json!({"session": "pty-kill"})),
    )
    .await
    .expect("kill must not hang")
    .expect("kill live shell");
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(out.content["killed"], serde_json::json!(true));

    // The session is gone (no zombie left to reap via the table).
    let err = read
        .run(&context, serde_json::json!({"session": "pty-kill"}))
        .await
        .expect_err("read after kill must fail");
    assert!(matches!(err, PrimeCortexError::NotFound(_)));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn open_confines_cwd_and_enforces_ownership() {
    let dir = temp_cwd("confine");
    std::fs::create_dir_all(dir.join("sub")).expect("fixture subdir");
    let context = ctx(&dir, "pty-owner-a");
    let open = ShellOpenTool;
    let read = ShellReadTool;

    // cwd escape at open time is refused.
    let err = open
        .run(
            &context,
            serde_json::json!({"session": "pty-confine", "cwd": "../outside"}),
        )
        .await
        .expect_err("cwd escape at open must fail");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );

    let out = open
        .run(
            &context,
            serde_json::json!({"session": "pty-confine", "cwd": "sub"}),
        )
        .await
        .expect("open in subdir");
    assert_eq!(out.content["cwd"], serde_json::json!("sub"));

    // A different agent session may not touch this PTY session.
    let stranger = ctx(&dir, "pty-owner-b");
    let err = read
        .run(&stranger, serde_json::json!({"session": "pty-confine"}))
        .await
        .expect_err("foreign session read must be denied");
    assert!(
        matches!(err, PrimeCortexError::PermissionDenied(_)),
        "got: {err:?}"
    );

    // Owner can still kill it (cleanup), then the key is gone.
    let kill = ShellKillTool;
    kill.run(&context, serde_json::json!({"session": "pty-confine"}))
        .await
        .expect("owner kill");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn definitions_gate_open_and_write_only() {
    let open = ShellOpenTool.definition();
    let write = ShellWriteTool.definition();
    let read = ShellReadTool.definition();
    let kill = ShellKillTool.definition();
    assert_eq!(open.name, "shell.open");
    assert!(open.requires_approval, "open executes code -> gated");
    assert_eq!(write.name, "shell.write");
    assert!(write.requires_approval, "write executes code -> gated");
    assert_eq!(read.name, "shell.read");
    assert!(!read.requires_approval);
    assert_eq!(kill.name, "shell.kill");
    assert!(!kill.requires_approval);
    // open/write execute code in the workspace: mutating, honestly.
    assert!(open.mutates, "shell.open must be mutating");
    assert!(write.mutates, "shell.write must be mutating");
    assert!(!read.mutates);
    assert!(!kill.mutates);
}

#[tokio::test]
async fn agent_can_list_read_and_write_shared_web_pty_terminal_without_stealing_scrollback() {
    let dir = std::env::temp_dir().join(format!("pc-pty-web-share-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let web_id = format!(
        "web-term-{}",
        primecortex_types::text::truncate_bytes(
            &uuid::Uuid::new_v4().to_string(),
            6
        )
    );

    // 1. User opens a live terminal in the Web UI (owner = "web")
    let info = web_open_session(&dir, &web_id, None).expect("web_open_session");
    assert_eq!(info.owner, "web");
    web_write_session(&web_id, "echo SHARED_WEB_TERM_777\n").expect("web_write");
    tokio::time::sleep(Duration::from_millis(350)).await;

    // 2. WebSocket subscriber gets non-destructive scrollback snapshot (must NOT wipe agent buffer!)
    let (snap1, _rx) = web_subscribe_session(&web_id).expect("subscribe");
    assert!(snap1.contains("SHARED_WEB_TERM_777"), "snapshot: {snap1}");

    // 3. Agent in a separate session can see it in shell.list, read it, and write to it!
    let agent_ctx = ToolContext {
        cwd: dir.to_string_lossy().into_owned(),
        session_id: "agent-chat-42".to_owned(),
    };
    let listed = ShellListTool
        .run(&agent_ctx, serde_json::json!({}))
        .await
        .expect("shell.list");
    let sessions = listed.content["sessions"]
        .as_array()
        .expect("sessions array");
    assert!(
        sessions
            .iter()
            .any(|s| s["session"] == web_id && s["shared_web"] == true),
        "agent must see shared web terminal in shell.list: {sessions:?}"
    );

    let read1 = ShellReadTool
        .run(
            &agent_ctx,
            serde_json::json!({ "session": web_id, "wait_ms": 300 }),
        )
        .await
        .expect("shell.read");
    assert!(
        read1.content["output"]
            .as_str()
            .unwrap_or("")
            .contains("SHARED_WEB_TERM_777"),
        "agent read1: {:?}",
        read1.content
    );

    // 4. Even after unread delta is drained, agent peek / read on web session still sees scrollback
    let read2 = ShellReadTool
        .run(
            &agent_ctx,
            serde_json::json!({ "session": web_id, "wait_ms": 50 }),
        )
        .await
        .expect("shell.read scrollback fallback");
    assert_eq!(read2.content["from_scrollback"], true);
    assert!(
        read2.content["output"]
            .as_str()
            .unwrap_or("")
            .contains("SHARED_WEB_TERM_777")
    );

    // 5. Agent writes to the shared web terminal & web subscriber still has intact scrollback
    ShellWriteTool
        .run(
            &agent_ctx,
            serde_json::json!({ "session": web_id, "input": "echo AGENT_WROTE_888\n" }),
        )
        .await
        .expect("shell.write");
    tokio::time::sleep(Duration::from_millis(350)).await;
    let (snap2, _rx2) = web_subscribe_session(&web_id).expect("subscribe 2");
    assert!(snap2.contains("AGENT_WROTE_888"), "snap2: {snap2}");

    let _ = web_kill_session(&web_id);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Idle-TTL pruning (B16): a session untouched past the TTL is
/// terminated and forgotten at the next open; a touched session is
/// kept. Constants are pinned so the limits cannot silently vanish.
#[tokio::test]
async fn idle_expired_pty_sessions_are_pruned_on_open() {
    assert_eq!(MAX_PTY_SESSIONS, 32);
    assert_eq!(PTY_SESSION_IDLE_TTL, Duration::from_secs(30 * 60));
    let dir = temp_cwd("ttl");
    let context = ctx(&dir, "pty-ttl-owner");
    let stale_id = "pty-ttl-stale";
    let fresh_id = "pty-ttl-fresh";

    ShellOpenTool
        .run(&context, serde_json::json!({"session": stale_id}))
        .await
        .expect("open stale");
    ShellOpenTool
        .run(&context, serde_json::json!({"session": fresh_id}))
        .await
        .expect("open fresh");

    // Age only the stale session past the TTL.
    with_sessions(|table| {
        let stale = table.get_mut(stale_id).expect("stale session present");
        stale.last_activity = Instant::now() - PTY_SESSION_IDLE_TTL - Duration::from_secs(1);
        Ok(())
    })
    .expect("age stale session");

    // Opening a third session prunes the expired one (and only it).
    ShellOpenTool
        .run(&context, serde_json::json!({"session": "pty-ttl-third"}))
        .await
        .expect("open third");

    let remaining = web_list_sessions().expect("list sessions");
    let ids: Vec<&str> = remaining.iter().map(|s| s.id.as_str()).collect();
    assert!(!ids.contains(&stale_id), "expired session pruned: {ids:?}");
    assert!(ids.contains(&fresh_id), "fresh session kept: {ids:?}");

    let _ = web_kill_session(fresh_id);
    let _ = web_kill_session("pty-ttl-third");
    let _ = std::fs::remove_dir_all(&dir);
}
