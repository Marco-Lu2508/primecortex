//! Fake-CDP harness for `browser.run` / `browser.wait` / digest
//! tests: a scripted WebSocket server (no Chromium, no network
//! beyond loopback) plus a planted fake session. The server
//! answers `Runtime.evaluate` by the `pcx_*` markers the production
//! JS carries, records navigations/mouse presses/fills, and keeps
//! a tiny mutable page state (current URL, submitted flag, wait
//! poll counter) so multi-step scenarios run end to end.
use super::*;
use std::sync::{Arc as StdArc, Mutex as StdMutex};

/// One scripted page for `browser.find` fake-site scenarios.
#[derive(Debug, Clone)]
pub(crate) struct FakePage {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) text: String,
    pub(crate) links: Vec<String>,
}

/// Scripted page behaviour for one fake server instance.
#[derive(Debug, Clone)]
pub(crate) struct FakeCfg {
    pub(crate) url: String,
    pub(crate) title: String,
    pub(crate) page_text: String,
    pub(crate) submitted_text: String,
    /// `pcx_wait_check` answers false this many times, then true.
    pub(crate) wait_false_polls: usize,
    pub(crate) resolve_label: String,
    pub(crate) fill_label: String,
    pub(crate) submit_label: String,
    pub(crate) link_label: String,
    pub(crate) link_hrefs: Vec<String>,
    pub(crate) point_label: String,
    pub(crate) table_json: String,
    pub(crate) frames_json: String,
    pub(crate) digest_json: String,
    pub(crate) selector_text: String,
    pub(crate) consent_json: String,
    pub(crate) ax_nodes_json: String,
    /// Scripted site graph for `pcx_find_page` (by current URL).
    pub(crate) site: Vec<FakePage>,
    /// Scripted `pcx_wait_text` poll sequence (clamped; empty = `page_text`).
    pub(crate) wait_texts: Vec<String>,
    /// Structured (markdown-ish) page text returned for the
    /// `pcx_structured_text` extraction expression; empty falls
    /// back to `page_text`/`submitted_text`.
    pub(crate) structured_text: String,
}

impl Default for FakeCfg {
    fn default() -> Self {
        Self {
            url: "https://example.com/start".to_owned(),
            title: "Fake title".to_owned(),
            page_text: "Hello page".to_owned(),
            submitted_text: String::new(),
            wait_false_polls: 0,
            resolve_label: "Continue".to_owned(),
            fill_label: "Name".to_owned(),
            submit_label: "Reserve".to_owned(),
            link_label: "Continue".to_owned(),
            link_hrefs: vec!["https://example.com/page2".to_owned()],
            point_label: String::new(),
            table_json: r#"{"headers":[],"rows":[]}"#.to_owned(),
            frames_json: "[]".to_owned(),
            digest_json: r#"{"title":"Fake title","url":"https://example.com/start","text":"Hello page","links":[],"forms":[],"frames":[]}"#.to_owned(),
            selector_text: String::new(),
            consent_json: "[]".to_owned(),
            ax_nodes_json: "[]".to_owned(),
            site: Vec::new(),
            wait_texts: Vec::new(),
            structured_text: String::new(),
        }
    }
}

/// Mutable observations/tests read back after a run.
#[derive(Debug, Default)]
pub(crate) struct FakeState {
    pub(crate) url: String,
    pub(crate) pressed: usize,
    pub(crate) navigations: Vec<String>,
    pub(crate) wait_polls: usize,
    pub(crate) wait_text_polls: usize,
    pub(crate) link_calls: usize,
    pub(crate) submitted: bool,
    pub(crate) fill_set_exprs: Vec<String>,
    pub(crate) exprs: Vec<String>,
}

fn respond(
    state: &StdArc<StdMutex<FakeState>>,
    cfg: &FakeCfg,
    method: &str,
    req: &serde_json::Value,
) -> serde_json::Value {
    match method {
        "Runtime.evaluate" => {
            let expr = req
                .pointer("/params/expression")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            let value: String = {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.exprs.push(expr.clone());
                if expr.contains("pcx_consent_scan") {
                    cfg.consent_json.clone()
                } else if expr.contains("pcx_find_page") {
                    let page = cfg.site.iter().find(|p| p.url == st.url);
                    let (title, text, links) = match page {
                        Some(p) => (p.title.clone(), p.text.clone(), p.links.clone()),
                        None => (
                            cfg.title.clone(),
                            cfg.page_text.clone(),
                            cfg.link_hrefs.clone(),
                        ),
                    };
                    // Structured-extraction pages carry the
                    // markdown-ish rendering instead of flat text.
                    let text = if expr.contains("pcx_structured_text")
                        && !cfg.structured_text.is_empty()
                        && page.is_none()
                    {
                        cfg.structured_text.clone()
                    } else {
                        text
                    };
                    serde_json::json!({"title": title, "url": st.url.clone(), "text": text, "links": links}).to_string()
                } else if expr.contains("pcx_wait_text") {
                    let idx = st
                        .wait_text_polls
                        .min(cfg.wait_texts.len().saturating_sub(1));
                    st.wait_text_polls += 1;
                    let raw_text = if cfg.wait_texts.is_empty() {
                        cfg.page_text.clone()
                    } else {
                        cfg.wait_texts
                            .get(idx)
                            .cloned()
                            .unwrap_or_else(|| cfg.page_text.clone())
                    };
                    // Emulate the JS ignore_selector exclusion for
                    // scripted ticking-clock lines.
                    if expr.contains("#clock") {
                        raw_text
                            .lines()
                            .filter(|l| !l.contains("tick:"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        raw_text
                    }
                } else if expr.contains("pcx_digest") {
                    cfg.digest_json.clone()
                } else if expr.contains("pcx_wait_check") {
                    st.wait_polls += 1;
                    if st.wait_polls > cfg.wait_false_polls {
                        "true".into()
                    } else {
                        "false".into()
                    }
                } else if expr.contains("pcx_run_resolve") {
                    serde_json::json!({"x": 100.0, "y": 120.0, "label": cfg.resolve_label})
                        .to_string()
                } else if expr.contains("pcx_run_fill_pre") {
                    serde_json::json!({"x": 100.0, "y": 120.0, "label": cfg.fill_label, "tag": "input"}).to_string()
                } else if expr.contains("pcx_run_fill_set") {
                    st.fill_set_exprs.push(expr.clone());
                    "ok".into()
                } else if expr.contains("pcx_run_submit_pre") {
                    st.submitted = true;
                    serde_json::json!({"x": 100.0, "y": 120.0, "label": cfg.submit_label, "via": "click"}).to_string()
                } else if expr.contains("pcx_run_submit_form") {
                    "ok".into()
                } else if expr.contains("pcx_run_link") {
                    let idx = st.link_calls.min(cfg.link_hrefs.len().saturating_sub(1));
                    st.link_calls += 1;
                    let href = cfg.link_hrefs.get(idx).cloned().unwrap_or_default();
                    serde_json::json!({"x": 100.0, "y": 120.0, "label": cfg.link_label, "href": href}).to_string()
                } else if expr.contains("pcx_run_table") {
                    cfg.table_json.clone()
                } else if expr.contains("pcx_run_frames") {
                    cfg.frames_json.clone()
                } else if expr.contains("pcx_run_extract_selector") {
                    cfg.selector_text.clone()
                } else if expr.contains("pcx_structured_text") {
                    if !cfg.structured_text.is_empty() {
                        cfg.structured_text.clone()
                    } else if st.submitted && !cfg.submitted_text.is_empty() {
                        cfg.submitted_text.clone()
                    } else {
                        cfg.page_text.clone()
                    }
                } else if expr.contains("elementFromPoint") {
                    cfg.point_label.clone()
                } else if expr == "location.href" {
                    st.url.clone()
                } else if expr == "document.title" {
                    cfg.title.clone()
                } else if expr == "document.readyState" {
                    "complete".into()
                } else if expr.contains("document.body ? document.body.innerText") {
                    if st.submitted && !cfg.submitted_text.is_empty() {
                        cfg.submitted_text.clone()
                    } else {
                        cfg.page_text.clone()
                    }
                } else {
                    String::new()
                }
            };
            serde_json::json!({"result": {"type": "string", "value": value}})
        }
        "Accessibility.getFullAXTree" => {
            let nodes: serde_json::Value =
                serde_json::from_str(&cfg.ax_nodes_json).unwrap_or(serde_json::json!([]));
            serde_json::json!({"nodes": nodes})
        }
        "Page.navigate" => {
            let url = req
                .pointer("/params/url")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_owned();
            let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
            st.navigations.push(url.clone());
            st.url = url;
            serde_json::json!({})
        }
        "Input.dispatchMouseEvent" => {
            if req.pointer("/params/type").and_then(|v| v.as_str()) == Some("mousePressed") {
                let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                st.pressed += 1;
            }
            serde_json::json!({})
        }
        "Page.getFrameTree" => serde_json::json!({"frameTree": {"frame": {"id": "root"}}}),
        "DOM.getBoxModel" => {
            serde_json::json!({"model": {"content": [0.0, 0.0, 100.0, 0.0, 100.0, 20.0, 0.0, 20.0]}})
        }
        _ => serde_json::json!({}),
    }
}

/// Start the fake CDP server for `cfg`; returns its socket address
/// and the shared observation state.
pub(crate) async fn start_run_fake(
    cfg: FakeCfg,
) -> (std::net::SocketAddr, StdArc<StdMutex<FakeState>>) {
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    let state = StdArc::new(StdMutex::new(FakeState {
        url: cfg.url.clone(),
        ..FakeState::default()
    }));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind fake cdp");
    let addr = listener.local_addr().expect("fake cdp addr");
    let state_srv = StdArc::clone(&state);
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let st = StdArc::clone(&state_srv);
            let cfg_c = cfg.clone();
            tokio::spawn(async move {
                let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                while let Some(Ok(Message::Text(txt))) = ws.next().await {
                    let Ok(req) = serde_json::from_str::<serde_json::Value>(&txt) else {
                        continue;
                    };
                    let Some(id) = req.get("id").and_then(|v| v.as_i64()) else {
                        continue;
                    };
                    let method = req
                        .get("method")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_owned();
                    let result = respond(&st, &cfg_c, &method, &req);
                    let _ = ws
                        .send(Message::Text(
                            serde_json::json!({"id": id, "result": result})
                                .to_string()
                                .into(),
                        ))
                        .await;
                }
            });
        }
    });
    (addr, state)
}

/// Plant a fake session under `key` wired to a fresh fake server
/// and return the tool context that owns it.
pub(crate) async fn plant_run_fake(
    key: &str,
    cfg: FakeCfg,
) -> (ToolContext, StdArc<StdMutex<FakeState>>) {
    let (addr, state) = start_run_fake(cfg).await;
    let ws_url = format!("ws://{addr}/devtools/page/fake");
    plant_fake_session(key, &ws_url, None)
        .await
        .expect("plant fake run session");
    let ctx = ToolContext {
        cwd: std::env::temp_dir().to_string_lossy().into_owned(),
        session_id: key.to_owned(),
    };
    (ctx, state)
}

/// Run `tool` with a hard timeout so a fake-server mismatch fails
/// the test instead of hanging the suite.
pub(crate) async fn run_tool_timeout<T>(fut: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), fut)
        .await
        .expect("tool run must not hang")
}
