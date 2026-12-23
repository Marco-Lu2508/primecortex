//! B6 pipe transport tests: env-switch parsing, argv shape, and a
//! fake CDP peer over a real fd 3/4 pipe pair (launch handshake,
//! flattened-session command, screencast event, close-on-EOF). No
//! real Chromium participates; the fake peer is a small Python
//! script speaking the same NUL-delimited JSON protocol.

use super::super::pipe_connect::first_page_target_id;
use super::cdp_transport_from_value;
use crate::builtins::browser_session::*;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[test]
fn cdp_transport_env_switch_tcp_opt_in_pipe_default() {
    let default = if cfg!(unix) {
        CdpTransport::Pipe
    } else {
        CdpTransport::Tcp
    };
    assert_eq!(cdp_transport_from_value(None), default);
    assert_eq!(cdp_transport_from_value(Some("")), default);
    assert_eq!(cdp_transport_from_value(Some("garbage")), default);
    assert_eq!(cdp_transport_from_value(Some("pipe")), default);
    assert_eq!(cdp_transport_from_value(Some("tcp")), CdpTransport::Tcp);
    assert_eq!(cdp_transport_from_value(Some(" TCP ")), CdpTransport::Tcp);
}

#[test]
fn pipe_argv_has_no_debugging_port_tcp_argv_keeps_it() {
    let profile = std::path::PathBuf::from("/tmp/pc-pipe-test-profile");
    let pipe = chromium_argv_for_transport(
        CdpTransport::Pipe,
        "/usr/bin/chromium",
        9222,
        &profile,
        None,
    );
    assert!(
        pipe.iter().any(|a| a == "--remote-debugging-pipe"),
        "pipe argv must carry the pipe switch: {pipe:?}"
    );
    assert!(
        !pipe
            .iter()
            .any(|a| a.starts_with("--remote-debugging-port")),
        "launched (pipe) browsers must not open a debugging port: {pipe:?}"
    );
    assert!(
        !pipe
            .iter()
            .any(|a| a.starts_with("--remote-debugging-address")),
        "pipe argv needs no loopback address flag: {pipe:?}"
    );
    let tcp =
        chromium_argv_for_transport(CdpTransport::Tcp, "/usr/bin/chromium", 9222, &profile, None);
    assert!(tcp.iter().any(|a| a == "--remote-debugging-port=9222"));
    assert!(!tcp.iter().any(|a| a == "--remote-debugging-pipe"));
    // Everything else (profile, headless) is shared between transports.
    let shared = |argv: &[String], flag: &str| argv.iter().any(|a| a == flag);
    for flag in ["--headless=new", "--disable-gpu"] {
        assert!(
            shared(&pipe, flag) && shared(&tcp, flag),
            "shared flag {flag}"
        );
    }
}

#[test]
fn first_page_target_id_picks_first_page_entry() {
    let value = serde_json::json!({
        "targetInfos": [
            {"targetId": "bg", "type": "background_page"},
            {"targetId": "page-1", "type": "page"},
            {"targetId": "page-2", "type": "page"},
        ]
    });
    assert_eq!(first_page_target_id(&value).as_deref(), Some("page-1"));
    assert_eq!(first_page_target_id(&serde_json::json!({})), None);
    assert_eq!(
        first_page_target_id(&serde_json::json!({"targetInfos": []})),
        None
    );
}

/// Fake Chromium: answers the pipe handshake, a flattened-session
/// `Runtime.evaluate`, and one screencast frame event; exits when
/// the parent closes fd 3 (EOF).
#[cfg(unix)]
const FAKE_PEER_PY: &str = r#"
import os, json
r = os.fdopen(3, 'rb', buffering=0)
w = os.fdopen(4, 'wb', buffering=0)
def read_msg():
    buf = b''
    while b'\x00' not in buf:
        chunk = r.read(1)
        if not chunk:
            return None
        buf += chunk
    return json.loads(buf.rstrip(b'\x00').decode())
def send(obj):
    w.write(json.dumps(obj).encode() + b'\x00')
    w.flush()
while True:
    msg = read_msg()
    if msg is None:
        break
    mid = msg.get('id')
    method = msg.get('method', '')
    if method == 'Target.getTargets':
        send({'id': mid, 'result': {'targetInfos': [
            {'targetId': 'bg-1', 'type': 'background_page', 'url': '', 'title': ''},
            {'targetId': 'page-1', 'type': 'page', 'url': 'about:blank', 'title': 'Fake'},
        ]}})
    elif method == 'Target.attachToTarget':
        send({'id': mid, 'result': {'sessionId': 'sess-1'}})
    elif method == 'Runtime.evaluate':
        if msg.get('sessionId') == 'sess-1':
            send({'id': mid, 'sessionId': 'sess-1',
                  'result': {'result': {'type': 'string', 'value': 'FakeTitle'}}})
        else:
            send({'id': mid, 'error': {'code': -1, 'message': 'missing session'}})
    elif method == 'Page.startScreencast':
        send({'id': mid, 'sessionId': 'sess-1', 'result': {}})
        send({'sessionId': 'sess-1', 'method': 'Page.screencastFrame',
              'params': {'data': 'Zm9v', 'sessionId': 7,
                         'metadata': {'deviceWidth': 1280, 'deviceHeight': 800}}})
    else:
        resp = {'id': mid, 'result': {}}
        if 'sessionId' in msg:
            resp['sessionId'] = msg['sessionId']
        send(resp)
"#;

#[cfg(unix)]
#[tokio::test]
async fn pipe_launch_command_event_and_close_against_fake_peer() {
    let dir = std::env::temp_dir().join(format!(
        "pc-pipe-peer-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    std::fs::create_dir_all(&dir).expect("mkdir");
    let script = dir.join("fake_peer.py");
    std::fs::write(&script, FAKE_PEER_PY).expect("write fake peer");
    let profile = dir.join("profile");
    std::fs::create_dir_all(&profile).expect("profile");

    let argv = chromium_argv_for_transport(CdpTransport::Pipe, "python3", 0, &profile, None);
    let mut cmd = Command::new("python3");
    cmd.arg(&script)
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let (mut pipe_parent, pipe_child_ends) =
        prepare_pipe_launch_std(&mut cmd).expect("prepare pipe");
    let mut child = cmd.spawn().expect("spawn fake peer");
    drop(pipe_child_ends);
    let capture = StderrCapture::attach(&mut child);
    let (frame_tx, mut frame_rx) = watch::channel(None);
    let (meta_tx, _) = watch::channel(BrowserPageMeta {
        url: "about:blank".to_owned(),
        title: String::new(),
        width: 1280,
        height: 800,
    });
    let diagnostics = Arc::new(Mutex::new(std::collections::VecDeque::new()));
    let launched = connect_launched_cdp(
        CdpTransport::Pipe,
        &mut child,
        &capture,
        0,
        Duration::from_secs(10),
        "pipe-test",
        frame_tx,
        meta_tx,
        diagnostics,
        allow_private_fetch_flag(false),
        Arc::new(PrivateOriginAllowlist::default()),
        pipe_parent.take(),
        &super::fetch_policy::FetchPolicy::default(),
    )
    .await
    .expect("pipe launch handshake");
    assert_eq!(launched.target_id, "page-1");
    assert!(launched.pipe, "session must be pipe-backed");
    assert_eq!(launched.debug_port, 0, "no TCP debugging port exists");

    // Command path: flattened-session Runtime.evaluate.
    let res = launched
        .conn
        .call(
            "Runtime.evaluate",
            serde_json::json!({"expression": "document.title", "returnByValue": true}),
        )
        .await
        .expect("evaluate over pipe");
    assert_eq!(
        res.pointer("/result/value").and_then(|v| v.as_str()),
        Some("FakeTitle"),
        "flattened session command must round-trip: {res:?}"
    );

    // Event path: fire-and-forget startScreencast; the fake peer
    // emits one Page.screencastFrame event.
    launched
        .conn
        .fire("Page.startScreencast", serde_json::json!({}))
        .expect("fire screencast");
    let frame = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(packet) = frame_rx.borrow().clone() {
                break packet;
            }
            if frame_rx.changed().await.is_err() {
                break frame_rx.borrow().clone().expect("frame packet");
            }
        }
    })
    .await
    .expect("screencast frame must arrive over the pipe");
    assert_eq!(frame.jpeg, b"foo", "base64 jpeg payload decoded");
    assert_eq!((frame.width, frame.height), (1280, 800));

    // Close path: dropping the connection closes fd 3; the fake
    // peer sees EOF and exits on its own.
    drop(launched);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait().expect("try_wait") {
            Some(_) => break,
            None => {
                assert!(
                    Instant::now() < deadline,
                    "fake peer must exit after the pipe closes"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
