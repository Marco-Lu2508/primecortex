use super::*;
use crate::ToolContext;
use primecortex_types::PrimeCortexError;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn ctx() -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: "code-exec-test".into(),
    }
}

#[test]
fn snippet_argv_dispatches_known_languages() {
    assert_eq!(
        snippet_argv("python", "print(1)").expect("python"),
        ["python3", "-c", "print(1)"]
    );
    assert_eq!(
        snippet_argv("python3", "x").expect("python3"),
        ["python3", "-c", "x"]
    );
    assert_eq!(
        snippet_argv("sh", "echo hi").expect("sh"),
        ["sh", "-c", "echo hi"]
    );
    assert_eq!(
        snippet_argv("node", "1+1").expect("node"),
        ["node", "-e", "1+1"]
    );
    assert!(snippet_argv("ruby", "puts 1").is_none());
    assert!(snippet_argv("", "x").is_none());
}

#[test]
fn code_exec_definition_is_approval_gated() {
    let def = CodeExecTool.definition();
    assert_eq!(def.name, "code.exec");
    assert!(def.requires_approval, "code.exec must require approval");
    let params = def.parameters.to_string();
    assert!(
        params.contains("allow_net"),
        "definition must expose allow_net: {params}"
    );
}

#[test]
fn backend_resolution_prefers_launcher_then_unshare_then_bwrap() {
    let unshare = Some(PathBuf::from("/usr/bin/unshare"));
    let bwrap = Some(PathBuf::from("/usr/bin/bwrap"));
    // Launcher wins when it exists on disk.
    let launcher_dir = std::env::temp_dir().join(format!("pc-resolve-{}", std::process::id()));
    std::fs::create_dir_all(&launcher_dir).expect("mkdir");
    let launcher_file = launcher_dir.join("fake-launcher");
    std::fs::write(&launcher_file, "x").expect("write fake launcher");
    let got = resolve_backend_inner(
        Some(launcher_file.to_string_lossy().into_owned()),
        unshare.clone(),
        bwrap.clone(),
        true,
        true,
        false,
        true,
    );
    assert_eq!(got.kind(), "launcher");
    let _ = std::fs::remove_dir_all(&launcher_dir);
    // No launcher: probed unshare wins over probed bwrap.
    assert_eq!(
        resolve_backend_inner(
            None,
            unshare.clone(),
            bwrap.clone(),
            true,
            true,
            false,
            true
        )
        .kind(),
        "unshare_namespaces"
    );
    // Unshare probe failed: bwrap wins.
    assert_eq!(
        resolve_backend_inner(
            None,
            unshare.clone(),
            bwrap.clone(),
            false,
            true,
            false,
            true
        )
        .kind(),
        "bwrap"
    );
    // Both probes failed + allow_net=false: honest None naming every check.
    let got = resolve_backend_inner(
        None,
        unshare.clone(),
        bwrap.clone(),
        false,
        false,
        false,
        false,
    );
    assert_eq!(got.kind(), "none");
    if let SandboxBackend::None { reason } = &got {
        assert!(reason.contains("unshare"), "reason: {reason}");
        assert!(reason.contains("bwrap"), "reason: {reason}");
        assert!(reason.contains("allow_net=false"), "reason: {reason}");
        assert!(reason.contains(SANDBOX_ENV), "reason: {reason}");
    }
    // Both probes failed + allow_net=true + operator unsandboxed opt-in:
    // rlimit fallback.
    if cfg!(unix) {
        assert_eq!(
            resolve_backend_inner(None, unshare, bwrap, false, false, true, true).kind(),
            "rlimit_fallback"
        );
    }
    // No helpers at all + allow_net=true + operator opt-in: still fallback.
    if cfg!(unix) {
        assert_eq!(
            resolve_backend_inner(None, None, None, false, false, true, true).kind(),
            "rlimit_fallback"
        );
    }
    // Regression (B9): allow_net=true WITHOUT the operator opt-in must
    // NOT reach the unsandboxed rlimit fallback — the model controls
    // allow_net, only the operator may permit no-isolation runs.
    let refused = resolve_backend_inner(None, None, None, false, false, true, false);
    assert_eq!(refused.kind(), "none");
    if let SandboxBackend::None { reason } = &refused {
        assert!(
            reason.contains(UNSANDBOXED_ENV),
            "refusal must name the operator opt-in: {reason}"
        );
    }
    // Only the exact value "1" counts as the operator opt-in.
    assert!(unsandboxed_fallback_allowed(Some("1")));
    assert!(unsandboxed_fallback_allowed(Some(" 1 ")));
    assert!(!unsandboxed_fallback_allowed(Some("true")));
    assert!(!unsandboxed_fallback_allowed(Some("0")));
    assert!(!unsandboxed_fallback_allowed(None));
}

#[test]
fn backend_argv_shapes_are_pinned() {
    let wd = Path::new("/tmp/pc-wd");
    let argv = vec!["python3".to_owned(), "-c".to_owned(), "x".to_owned()];
    // Launcher: <launcher> <workdir> <argv...>
    assert_eq!(
        backend_argv(&SandboxBackend::Launcher("/bin/sbx".into()), wd, &argv),
        vec!["/bin/sbx", "/tmp/pc-wd", "python3", "-c", "x"]
    );
    // Unshare without net: -r -m -n -p -f -- <argv...>
    assert_eq!(
        backend_argv(
            &SandboxBackend::Unshare {
                binary: "unshare".into(),
                allow_net: false,
            },
            wd,
            &argv
        ),
        vec![
            "unshare", "-r", "-m", "-n", "-p", "-f", "--", "python3", "-c", "x"
        ]
    );
    // Unshare with net: no -n.
    assert_eq!(
        backend_argv(
            &SandboxBackend::Unshare {
                binary: "unshare".into(),
                allow_net: true,
            },
            wd,
            &argv
        ),
        vec![
            "unshare", "-r", "-m", "-p", "-f", "--", "python3", "-c", "x"
        ]
    );
    // Bwrap without net: --unshare-net + bind/chdir to the workdir.
    let bwrap_argv = backend_argv(
        &SandboxBackend::Bwrap {
            binary: "bwrap".into(),
            allow_net: false,
        },
        wd,
        &argv,
    );
    assert!(bwrap_argv.contains(&"--unshare-net".to_owned()));
    assert!(bwrap_argv.contains(&"--ro-bind".to_owned()));
    assert!(bwrap_argv.contains(&"--bind".to_owned()));
    assert!(bwrap_argv.contains(&"--chdir".to_owned()));
    assert_eq!(bwrap_argv.last().expect("last"), "x");
    // Bwrap with net: no --unshare-net anywhere.
    let bwrap_net = backend_argv(
        &SandboxBackend::Bwrap {
            binary: "bwrap".into(),
            allow_net: true,
        },
        wd,
        &argv,
    );
    assert!(!bwrap_net.contains(&"--unshare-net".to_owned()));
    // Fallback: bare argv.
    assert_eq!(
        backend_argv(
            &SandboxBackend::FallbackRlimit { allow_net: true },
            wd,
            &argv
        ),
        argv
    );
    // None: empty argv (never spawned).
    assert!(backend_argv(&SandboxBackend::None { reason: "x".into() }, wd, &argv).is_empty());
}

/// On hosts where the namespace probe fails (this dev host: unshare
/// EPERM, no bwrap), `allow_net=false` must stay honest `Unsupported`
/// and run nothing. On hosts where the probe passes, the snippet runs
/// inside a fresh network namespace and cannot reach the loopback
/// listener — also asserted here. Either way the snippet never
/// connects: the listener must observe zero connections.
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_without_net_cannot_reach_loopback_listener() {
    use std::io::{Read as _, Write as _};
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };

    // Loopback-only test listener (127.0.0.1): any accepted connection
    // proves the snippet reached the host network.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let port = listener.local_addr().expect("local addr").port();
    listener
        .set_nonblocking(true)
        .expect("nonblocking listener");
    let mut accepted = 0usize;

    let code = format!(
        "import socket; s=socket.socket(); s.settimeout(3); \
         s.connect(('127.0.0.1', {port})); s.sendall(b'hi'); print('connected')"
    );
    let out = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": code, "language": "python", "timeout_seconds": 10}),
        )
        .await;

    // Drain any pending connections non-blockingly.
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                accepted += 1;
                let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                let mut buf = [0u8; 16];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(b"pong");
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
            Err(_) => break,
        }
    }

    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    }

    assert_eq!(
        accepted, 0,
        "snippet without allow_net must not reach the loopback listener"
    );
    match out {
        Err(e) => {
            // Honest Unsupported on hosts without a namespace backend.
            assert!(
                matches!(e, PrimeCortexError::Unsupported(_)),
                "expected Unsupported, got: {e:?}"
            );
        }
        Ok(out) => {
            // Probed unshare/bwrap host: snippet ran isolated; connect fails.
            assert!(!out.is_error, "got: {}", out.content);
            let isolation = out.content["isolation"].as_str().unwrap_or("");
            assert!(
                ["unshare_namespaces", "bwrap"].contains(&isolation),
                "isolated run must be namespace/bwrap labelled, got: {isolation:?} ({})",
                out.content
            );
            assert_ne!(
                out.content["exit_code"],
                serde_json::json!(0),
                "connect inside the net namespace must fail: {}",
                out.content
            );
            let stdout = out.content["stdout"].as_str().unwrap_or("");
            assert!(
                !stdout.contains("connected"),
                "snippet must not connect: {stdout}"
            );
        }
    }
}

/// Regression (B9), live: with no sandbox helpers discoverable (empty
/// PATH) and no operator opt-in, `allow_net=true` must be refused —
/// the model alone cannot reach the unsandboxed rlimit fallback.
#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_allow_net_without_operator_optin_is_refused() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous_sandbox = std::env::var(SANDBOX_ENV).ok();
    let previous_unsandboxed = std::env::var(UNSANDBOXED_ENV).ok();
    let previous_path = std::env::var_os("PATH");
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(UNSANDBOXED_ENV) };
    // Empty PATH: unshare/bwrap cannot be discovered or probed.
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var("PATH", "") };
    let result = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "print('must-not-run')", "language": "python", "allow_net": true, "timeout_seconds": 10}),
        )
        .await;
    match previous_sandbox {
        Some(value) => {
            // SAFETY: still under ENV_LOCK; restoring the original value.
            unsafe { std::env::set_var(SANDBOX_ENV, value) };
        }
        None => {
            // SAFETY: still under ENV_LOCK; clearing our own test value.
            unsafe { std::env::remove_var(SANDBOX_ENV) };
        }
    }
    match previous_unsandboxed {
        Some(value) => {
            // SAFETY: still under ENV_LOCK; restoring the original value.
            unsafe { std::env::set_var(UNSANDBOXED_ENV, value) };
        }
        None => {
            // SAFETY: still under ENV_LOCK; clearing our own test value.
            unsafe { std::env::remove_var(UNSANDBOXED_ENV) };
        }
    }
    match previous_path {
        Some(value) => {
            // SAFETY: still under ENV_LOCK; restoring the original value.
            unsafe { std::env::set_var("PATH", value) };
        }
        None => {
            // SAFETY: still under ENV_LOCK; clearing our own test value.
            unsafe { std::env::remove_var("PATH") };
        }
    }
    let err = result.expect_err("allow_net=true without operator opt-in must be refused");
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(
        format!("{err}").contains(UNSANDBOXED_ENV),
        "refusal must name the operator opt-in: {err}"
    );
}

/// With `allow_net = true` on a host without namespace backends, the
/// rlimit fallback runs the snippet (and the run is labelled
/// `rlimit_fallback` — never dressed up as full isolation). On hosts
/// with probed namespaces the same call uses the namespace backend.
#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_allow_net_runs_with_honest_isolation_label() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    let previous_unsandboxed = std::env::var(UNSANDBOXED_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(UNSANDBOXED_ENV, "1") };
    let out = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "print('fallback-ran')", "language": "python", "allow_net": true, "timeout_seconds": 10}),
        )
        .await;
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    match previous_unsandboxed {
        Some(value) => {
            // SAFETY: still under ENV_LOCK; restoring the original value.
            unsafe { std::env::set_var(UNSANDBOXED_ENV, value) };
        }
        None => {
            // SAFETY: still under ENV_LOCK; clearing our own test value.
            unsafe { std::env::remove_var(UNSANDBOXED_ENV) };
        }
    }
    let out = out.expect("allow_net=true must run on unix (namespace or fallback)");
    assert!(!out.is_error, "got: {}", out.content);
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(out.content["stdout"], serde_json::json!("fallback-ran\n"));
    let isolation = out.content["isolation"].as_str().expect("isolation label");
    assert!(
        ["rlimit_fallback", "unshare_namespaces", "bwrap"].contains(&isolation),
        "unexpected isolation label: {isolation}"
    );
}

/// Cargo-shaped output through `code.exec` (via a `sh` snippet printing a
/// `--message-format=json` fixture): structured lines, duplicate removed,
/// exit code and `is_error` unchanged by the shaping.
#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_shapes_cargo_like_output_without_changing_exit_code() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    let previous_unsandboxed = std::env::var(UNSANDBOXED_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(UNSANDBOXED_ENV, "1") };
    let line = serde_json::json!({
        "reason": "compiler-message",
        "message": {
            "level": "error",
            "code": {"code": "E0425", "explanation": null},
            "message": "cannot find value `x` in this scope",
            "spans": [{
                "file_name": "src/lib.rs", "line_start": 7, "line_end": 7,
                "column_start": 2, "column_end": 3, "is_primary": true
            }],
            "children": []
        }
    })
    .to_string();
    let code = format!("printf '%s\\n%s\\n' '{line}' '{line}'; exit 101");
    let out = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": code, "language": "sh", "allow_net": true, "timeout_seconds": 10}),
        )
        .await;
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    match previous_unsandboxed {
        Some(value) => {
            // SAFETY: still under ENV_LOCK; restoring the original value.
            unsafe { std::env::set_var(UNSANDBOXED_ENV, value) };
        }
        None => {
            // SAFETY: still under ENV_LOCK; clearing our own test value.
            unsafe { std::env::remove_var(UNSANDBOXED_ENV) };
        }
    }
    let out = out.expect("allow_net=true must run on unix (namespace or fallback)");
    assert!(!out.is_error, "got: {}", out.content);
    assert_eq!(out.content["exit_code"], serde_json::json!(101));
    let stdout = out.content["stdout"].as_str().expect("stdout");
    assert!(
        stdout.contains("error[E0425] src/lib.rs:7:2: cannot find value `x` in this scope"),
        "got: {stdout}"
    );
    assert_eq!(
        stdout.matches("cannot find value").count(),
        1,
        "got: {stdout}"
    );
    assert!(stdout.contains("1 duplicate(s) removed"), "got: {stdout}");
    assert_eq!(out.content["truncated"], serde_json::json!(true));
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_without_sandbox_is_honest_unsupported_and_runs_nothing() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::remove_var(SANDBOX_ENV) };
    let tool = CodeExecTool;
    let result = tool
        .run(
            &ctx(),
            serde_json::json!({"code": "print('must-not-run')", "language": "python"}),
        )
        .await;
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    }
    // Hosts without a namespace backend: honest `Unsupported` naming
    // the way to enable a sandbox, and nothing ran. Hosts WITH a probed
    // backend (CI runners): the snippet runs isolated and must be
    // labelled as such — either outcome is honest, a silent unlabelled
    // run is not.
    match result {
        Err(PrimeCortexError::Unsupported(message)) => {
            assert!(
                message.contains(SANDBOX_ENV)
                    || message.contains("unshare")
                    || message.contains("bwrap"),
                "must name the way to enable a sandbox, got: {message}"
            );
        }
        Ok(out) => {
            assert!(!out.is_error, "got: {}", out.content);
            let isolation = out.content["isolation"].as_str().unwrap_or("");
            assert!(
                ["unshare_namespaces", "bwrap"].contains(&isolation),
                "unconfigured run must be namespace/bwrap labelled, got: {isolation:?}"
            );
            assert_eq!(out.content["stdout"], serde_json::json!("must-not-run\n"));
        }
        Err(other) => panic!("expected Unsupported or a labelled isolated run, got: {other:?}"),
    }
}

#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_missing_sandbox_binary_is_unsupported() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(SANDBOX_ENV, "/nonexistent/pc-no-such-sandbox") };
    let err = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "echo hi", "language": "sh"}),
        )
        .await
        .expect_err("missing sandbox binary must be Unsupported");
    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    assert!(
        matches!(err, PrimeCortexError::Unsupported(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains("does not exist"), "got: {err}");
}

#[tokio::test]
async fn code_exec_rejects_unknown_language_before_sandbox_check() {
    let err = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "x", "language": "cobol"}),
        )
        .await
        .expect_err("unknown language must fail");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
    assert!(format!("{err}").contains("cobol"), "got: {err}");
}

#[tokio::test]
async fn code_exec_rejects_empty_code() {
    let err = CodeExecTool
        .run(&ctx(), serde_json::json!({"code": "   "}))
        .await
        .expect_err("empty code must fail");
    assert!(
        matches!(err, PrimeCortexError::InvalidInput(_)),
        "got: {err:?}"
    );
}

/// With a configured launcher, the snippet really runs (through a
/// pass-through test "sandbox" that just execs argv — used only to
/// prove the plumbing: temp workdir, scrubbed env, caps, timeout).
/// On Unix the fixture is a tiny shell script written into a temp dir.
#[cfg(unix)]
#[tokio::test]
#[allow(
    clippy::await_holding_lock,
    reason = "holding the env lock across the awaited run() is the point"
)]
async fn code_exec_runs_through_configured_launcher() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = ENV_LOCK.lock().expect("env lock");
    let dir = std::env::temp_dir().join(format!("pc-codeexec-fixture-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let launcher = dir.join("pass-through-sandbox.sh");
    // Convention: <launcher> <workdir> <interpreter argv...>
    std::fs::write(
        &launcher,
        "#!/bin/sh\nworkdir=\"$1\"\nshift\ncd \"$workdir\" || exit 99\nexec \"$@\"\n",
    )
    .expect("write launcher");
    std::fs::set_permissions(&launcher, std::fs::Permissions::from_mode(0o755))
        .expect("chmod launcher");

    let previous = std::env::var(SANDBOX_ENV).ok();
    // SAFETY: guarded by ENV_LOCK; restored before the lock drops.
    unsafe { std::env::set_var(SANDBOX_ENV, launcher.to_string_lossy().into_owned()) };

    let out = CodeExecTool
        .run(
            &ctx(),
            serde_json::json!({"code": "printf sandbox-ran-from-tmp; pwd | grep -q primecortex-codeexec-", "language": "sh", "timeout_seconds": 10}),
        )
        .await;

    if let Some(value) = previous {
        // SAFETY: still under ENV_LOCK; restoring the original value.
        unsafe { std::env::set_var(SANDBOX_ENV, value) };
    } else {
        // SAFETY: still under ENV_LOCK; clearing our own test value.
        unsafe { std::env::remove_var(SANDBOX_ENV) };
    }
    let _ = std::fs::remove_dir_all(&dir);

    let out = out.expect("configured launcher must run the snippet");
    assert!(!out.is_error, "got: {}", out.content);
    assert_eq!(out.content["exit_code"], serde_json::json!(0));
    assert_eq!(
        out.content["stdout"],
        serde_json::json!("sandbox-ran-from-tmp")
    );
    assert_eq!(out.content["isolation"], serde_json::json!("launcher"));
}
