use super::*;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";

/// Fake desktop shell: answers control requests and serves one CDP
/// socket per tab, recording every method it receives.
struct FakeShell {
    shell: NativeBrowser,
    ops: Arc<Mutex<Vec<serde_json::Value>>>,
    methods: Arc<Mutex<Vec<(String, String)>>>,
}

async fn fake_shell() -> FakeShell {
    let ops = Arc::new(Mutex::new(Vec::new()));
    let methods = Arc::new(Mutex::new(Vec::new()));
    let tabs: Arc<Mutex<Vec<(String, String)>>> =
        Arc::new(Mutex::new(vec![("T-user".to_owned(), "user".to_owned())]));

    let control = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let cdp = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let shell = NativeBrowser {
        cdp_port: cdp.local_addr().expect("addr").port(),
        control_port: control.local_addr().expect("addr").port(),
        token: TOKEN.to_owned(),
    };
    let (ops_srv, tabs_srv) = (Arc::clone(&ops), Arc::clone(&tabs));
    tokio::spawn(async move {
        while let Ok((stream, _)) = control.accept().await {
            let mut reader = tokio::io::BufReader::new(stream);
            let mut line = String::new();
            let _ = reader.read_line(&mut line).await;
            let req: serde_json::Value = serde_json::from_str(&line).expect("json line");
            assert_eq!(req["token"], TOKEN);
            let mut reply = serde_json::json!({ "ok": true });
            {
                let mut tabs = tabs_srv.lock().expect("tabs");
                match req["op"].as_str().expect("op") {
                    "open" => {
                        let id = format!("T{}", tabs.len());
                        tabs.push((id.clone(), req["profile"].as_str().expect("p").to_owned()));
                        reply["target_id"] = serde_json::json!(id);
                    }
                    "list" => {
                        reply["tabs"] = tabs
                            .iter()
                            .enumerate()
                            .map(|(i, (id, p))| {
                                let active = i + 1 == tabs.len();
                                serde_json::json!({ "target_id": id, "profile": p, "active": active })
                            })
                            .collect();
                    }
                    "close" => tabs.retain(|(id, _)| req["target_id"] != id.as_str()),
                    "close_profile" => tabs.retain(|(_, p)| req["profile"] != p.as_str()),
                    _ => {}
                }
                ops_srv.lock().expect("ops").push(req);
            }
            let _ = reader
                .get_mut()
                .write_all(format!("{reply}\n").as_bytes())
                .await;
        }
    });
    let methods_srv = Arc::clone(&methods);
    tokio::spawn(async move {
        while let Ok((stream, _)) = cdp.accept().await {
            let methods = Arc::clone(&methods_srv);
            tokio::spawn(async move {
                let path = Arc::new(Mutex::new(String::new()));
                let seen = Arc::clone(&path);
                #[allow(clippy::result_large_err)]
                let callback =
                    move |req: &tokio_tungstenite::tungstenite::handshake::server::Request, res| {
                        *seen.lock().expect("path") = req.uri().path().to_owned();
                        Ok(res)
                    };
                let Ok(mut ws) = tokio_tungstenite::accept_hdr_async(stream, callback).await else {
                    return;
                };
                let target = path
                    .lock()
                    .expect("path")
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_owned();
                while let Some(Ok(msg)) = ws.next().await {
                    let Ok(text) = msg.into_text() else { continue };
                    let Ok(req) = serde_json::from_str::<serde_json::Value>(&text) else {
                        continue;
                    };
                    let method = req["method"].as_str().unwrap_or("").to_owned();
                    let expr = req["params"]["expression"].as_str().unwrap_or("");
                    let value = if expr.contains("innerWidth") {
                        "[900,640,1.25]"
                    } else {
                        "x"
                    };
                    methods
                        .lock()
                        .expect("methods")
                        .push((target.clone(), method));
                    let reply = serde_json::json!({
                        "id": req["id"], "result": { "result": { "type": "string", "value": value } }
                    });
                    if ws
                        .send(Message::Text(reply.to_string().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
        }
    });
    FakeShell {
        shell,
        ops,
        methods,
    }
}

fn allowlist() -> Arc<PrivateOriginAllowlist> {
    Arc::new(PrivateOriginAllowlist::default())
}

#[test]
fn env_parsing_needs_both_ports_and_a_real_token() {
    let ok = native_browser_from(Some("9001"), Some(" 9002 "), Some(TOKEN)).expect("valid");
    assert_eq!((ok.cdp_port, ok.control_port), (9001, 9002));
    for (cdp, ctl, tok) in [
        (None, Some("9002"), Some(TOKEN)),
        (Some("9001"), None, Some(TOKEN)),
        (Some("9001"), Some("9002"), None),
        (Some("0"), Some("9002"), Some(TOKEN)),
        (Some("nope"), Some("9002"), Some(TOKEN)),
        (Some("9001"), Some("9002"), Some("short")),
    ] {
        assert!(native_browser_from(cdp, ctl, tok).is_none());
    }
}

#[test]
fn isolated_profiles_are_stable_private_and_distinct() {
    assert_eq!(isolated_profile("a"), isolated_profile("a"));
    assert_ne!(isolated_profile("a"), isolated_profile("b"));
    for key in ["a", "user", "agent", "../x"] {
        let p = isolated_profile(key);
        assert!(p.starts_with("agent-") && p != USER_PROFILE && p != AGENT_PROFILE);
        assert!(validate_profile_name(&p).is_ok());
    }
}

#[test]
fn cursor_script_escapes_labels() {
    let js = cursor_script(10.4, 20.6, "click", "\"); alert(1); (\"");
    assert!(
        js.contains("(10,21,\"click\",\"\\\"); alert(1); (\\\"\")"),
        "{js}"
    );
}

#[tokio::test]
async fn agent_session_uses_a_private_tab_without_overriding_the_view() {
    let fake = fake_shell().await;
    let sess = launch_native_session(
        fake.shell.clone(),
        "shared",
        AGENT_PROFILE,
        false,
        Some("https://example.com"),
        allowlist(),
    )
    .await
    .expect("launch");
    assert_eq!((sess.width, sess.height), (900, 640));
    assert!(!sess.is_persistent());
    let ops = fake.ops.lock().expect("ops").clone();
    assert_eq!(ops[0]["op"], "open");
    assert_eq!(ops[0]["private"], true);
    let methods: Vec<String> = fake
        .methods
        .lock()
        .expect("m")
        .iter()
        .map(|(_, m)| m.clone())
        .collect();
    assert!(
        methods.iter().any(|m| m == "Fetch.enable"),
        "request guard must be armed"
    );
    assert!(methods.iter().any(|m| m == "Page.navigate"));
    assert!(
        !methods
            .iter()
            .any(|m| m.starts_with("Emulation.") || m.contains("creencast"))
    );
}

#[tokio::test]
async fn tab_operations_stay_inside_the_session_profile() {
    let fake = fake_shell().await;
    let key = "native-tabs-test";
    let sess = launch_native_session(
        fake.shell.clone(),
        key,
        "agent-tabs",
        false,
        None,
        allowlist(),
    )
    .await
    .expect("launch");
    insert_browser_session(key, Arc::new(tokio::sync::Mutex::new(sess))).expect("insert");

    assert_eq!(web_browser_tabs(key).await.expect("tabs").len(), 1);
    let two = web_browser_new_tab(key, Some("https://example.com"))
        .await
        .expect("new");
    assert_eq!(two.len(), 2);
    assert!(
        two.iter().all(|t| t.target_id != "T-user"),
        "user tab must stay hidden"
    );
    assert!(web_browser_switch_tab(key, "T-user").await.is_err());
    assert!(web_browser_close_tab(key, "T-user").await.is_err());

    let active = two
        .iter()
        .find(|t| t.active)
        .expect("active")
        .target_id
        .clone();
    let left = web_browser_close_tab(key, &active).await.expect("close");
    assert_eq!(left.len(), 1);
    assert!(left[0].active, "session follows the remaining tab");

    assert!(close_browser_session(key).await);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let ops = fake.ops.lock().expect("ops").clone();
    let last = ops.last().expect("op");
    assert_eq!(
        (last["op"].as_str(), last["profile"].as_str()),
        (Some("close_profile"), Some("agent-tabs"))
    );
    let user_left = fake.shell.tabs(USER_PROFILE).await.expect("tabs");
    assert_eq!(user_left.len(), 1, "user tab survives");
}

#[tokio::test]
async fn page_tools_of_the_panel_ask_only_the_tab_in_front() {
    let fake = fake_shell().await;
    fake.shell.open_tab("user", false, "").await.expect("tab");
    fake.shell.eval_in_front("1").await.expect("eval");
    let seen = fake.methods.lock().expect("methods").clone();
    assert_eq!(seen, [("T1".to_owned(), "Runtime.evaluate".to_owned())]);
}

#[tokio::test]
async fn persistent_profile_is_only_detached_on_close() {
    let fake = fake_shell().await;
    let mut sess = launch_native_session(
        fake.shell.clone(),
        "s",
        USER_PROFILE,
        true,
        None,
        allowlist(),
    )
    .await
    .expect("launch");
    assert!(sess.is_persistent());
    sess.shutdown();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        fake.ops
            .lock()
            .expect("ops")
            .iter()
            .all(|o| o["op"] != "close_profile")
    );
}
