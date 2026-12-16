//! CDP connection actor: split-socket writer, reader task and Fetch dispatch.
use super::*;

pub(crate) type CdpWs = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Non-blocking, split-socket CDP actor:
/// - `fire()` dispatches input events (`Input.dispatchMouseEvent/KeyEvent/insertText`)
///   in <1 ms with zero mutex contention and strict FIFO ordering.
/// - `call()` runs request/response CDP methods concurrently without blocking input.
/// - Background reader immediately ACKs `Page.screencastFrame` and pushes raw JPEG
///   bytes into the session's `watch` channel (30–60 FPS, zero backlog).
pub(crate) struct CdpConn {
    pub(crate) out_tx: mpsc::UnboundedSender<String>,
    pub(crate) pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>>,
    pub(crate) next_id: Arc<AtomicU64>,
    /// CDP Network in-flight tracker for honest `network_idle`.
    pub(crate) net_track: Arc<super::netidle::NetTrack>,
    pub(crate) tasks: [tokio::task::JoinHandle<()>; 2],
}

impl CdpConn {
    pub(crate) fn spawn(
        ws: CdpWs,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
    ) -> Arc<Self> {
        let (mut ws_sink, mut ws_stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        let write_task = tokio::spawn(async move {
            while let Some(txt) = out_rx.recv().await {
                if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
        });

        let pending_rd = Arc::clone(&pending);
        let ack_tx = out_tx.clone();
        // The reader shares the session's live flag: it loads it on
        // every `Fetch.requestPaused`, so flips after spawn apply.
        // The session's exact-origin allowlist rides along the same
        // way (fixed at launch, re-cloned on every tab re-attach).
        let allow_private_fetch_rd = Arc::clone(&allow_private_fetch);
        let allowlist_rd = Arc::clone(&private_allowlist);
        let next_id = Arc::new(AtomicU64::new(1));
        let net_track = Arc::new(super::netidle::NetTrack::default());
        let net_track_rd = Arc::clone(&net_track);
        let ack_next_id = Arc::clone(&next_id);
        let read_task = tokio::spawn(async move {
            let mut seq: u64 = 0;
            while let Some(Ok(msg)) = ws_stream.next().await {
                let Message::Text(txt) = msg else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<serde_json::Value>(&txt) else {
                    continue;
                };
                if let Some(id) = val.get("id").and_then(|v| v.as_u64()) {
                    let tx = pending_rd.lock().ok().and_then(|mut map| map.remove(&id));
                    if let Some(tx) = tx {
                        if let Some(err) = val.get("error") {
                            let _ = tx.send(Err(PrimeCortexError::Tool(format!(
                                "browser cdp error: {err}"
                            ))));
                        } else {
                            let _ = tx.send(Ok(val
                                .get("result")
                                .cloned()
                                .unwrap_or_else(|| serde_json::json!({}))));
                        }
                    }
                    continue;
                }
                match val.get("method").and_then(|v| v.as_str()) {
                    Some("Page.screencastFrame") => {
                        let Some(params) = val.get("params") else {
                            continue;
                        };
                        if let Some(sid) = params.get("sessionId").and_then(|v| v.as_u64()) {
                            // ACK immediately with a valid 32-bit CDP id so Chromium renders at full 60 FPS.
                            let ack_id = ack_next_id.fetch_add(1, Ordering::Relaxed);
                            let ack = serde_json::json!({
                                "id": ack_id,
                                "method": "Page.screencastFrameAck",
                                "params": { "sessionId": sid }
                            });
                            let _ = ack_tx.send(ack.to_string());
                        }
                        if let Some(b64) = params.get("data").and_then(|v| v.as_str())
                            && let Ok(jpeg) = decode_base64_std(b64)
                        {
                            seq = seq.wrapping_add(1);
                            let meta = params.get("metadata");
                            let cur_meta = meta_tx.borrow().clone();
                            let w = meta
                                .and_then(|m| m.get("deviceWidth"))
                                .and_then(|v| v.as_f64())
                                .map(|f| f.max(1.0) as u32)
                                .unwrap_or(cur_meta.width.max(1));
                            let h = meta
                                .and_then(|m| m.get("deviceHeight"))
                                .and_then(|v| v.as_f64())
                                .map(|f| f.max(1.0) as u32)
                                .unwrap_or(cur_meta.height.max(1));
                            let _ = frame_tx.send(Some(Arc::new(BrowserScreencastPacket {
                                jpeg,
                                width: w,
                                height: h,
                                seq,
                            })));
                        }
                    }
                    Some("Fetch.requestPaused") => {
                        // SSRF interception: every request (redirects and
                        // subresources included) is decided by the pure
                        // guard verdict before Chromium proceeds.
                        let Some(params) = val.get("params") else {
                            continue;
                        };
                        let Some(request_id) = params.get("requestId").and_then(|v| v.as_str())
                        else {
                            continue;
                        };
                        let url = params
                            .pointer("/request/url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        // Live shared flag (loaded per request): a
                        // flip on the session applies here immediately.
                        let allow_private = allow_private_fetch_rd.load(Ordering::Acquire);
                        let verdict = crate::builtins::browser_guard::fetch_verdict_for(
                            url,
                            allow_private,
                            &allowlist_rd,
                        );
                        let reply_id = ack_next_id.fetch_add(1, Ordering::Relaxed);
                        let reply = match verdict {
                            crate::builtins::browser_guard::FetchVerdict::Allow => {
                                serde_json::json!({
                                    "id": reply_id,
                                    "method": "Fetch.continueRequest",
                                    "params": { "requestId": request_id }
                                })
                            }
                            crate::builtins::browser_guard::FetchVerdict::Block => {
                                serde_json::json!({
                                    "id": reply_id,
                                    "method": "Fetch.failRequest",
                                    "params": {
                                        "requestId": request_id,
                                        "errorReason": "Aborted"
                                    }
                                })
                            }
                        };
                        let _ = ack_tx.send(reply.to_string());
                    }
                    Some("Page.frameNavigated") => {
                        if let Some(frame) = val.get("params").and_then(|p| p.get("frame"))
                            && frame.get("parentId").is_none()
                            && let Some(url) = frame.get("url").and_then(|v| v.as_str())
                        {
                            meta_tx.send_modify(|m| {
                                m.url = url.to_owned();
                            });
                        }
                    }
                    Some("Page.navigatedWithinDocument") => {
                        if let Some(url) = val
                            .get("params")
                            .and_then(|p| p.get("url"))
                            .and_then(|v| v.as_str())
                        {
                            meta_tx.send_modify(|m| {
                                m.url = url.to_owned();
                            });
                        }
                    }
                    Some("Runtime.consoleAPICalled") => {
                        if let Some(params) = val.get("params") {
                            let ctype =
                                params.get("type").and_then(|v| v.as_str()).unwrap_or("log");
                            if matches!(ctype, "error" | "warning" | "assert" | "log" | "info") {
                                let parts: Vec<String> = params
                                    .get("args")
                                    .and_then(|v| v.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|a| {
                                                a.get("value")
                                                    .map(|v| {
                                                        v.as_str()
                                                            .map(ToOwned::to_owned)
                                                            .unwrap_or_else(|| v.to_string())
                                                    })
                                                    .or_else(|| {
                                                        a.get("description")
                                                            .and_then(|v| v.as_str())
                                                            .map(ToOwned::to_owned)
                                                    })
                                            })
                                            .collect()
                                    })
                                    .unwrap_or_default();
                                let msg = parts.join(" ");
                                if !msg.trim().is_empty() {
                                    let lvl = if ctype == "assert" { "error" } else { ctype };
                                    push_diagnostic(&diagnostics, "console", lvl, msg);
                                }
                            }
                        }
                    }
                    Some("Runtime.exceptionThrown") => {
                        if let Some(details) = val.pointer("/params/exceptionDetails") {
                            let text = details
                                .pointer("/exception/description")
                                .and_then(|v| v.as_str())
                                .or_else(|| details.get("text").and_then(|v| v.as_str()))
                                .unwrap_or("uncaught exception");
                            let line = details
                                .get("lineNumber")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0);
                            push_diagnostic(
                                &diagnostics,
                                "exception",
                                "error",
                                format!("line {line}: {text}"),
                            );
                        }
                    }
                    Some("Network.requestWillBeSent") => {
                        super::netidle::track_sent(&net_track_rd, &val)
                    }
                    Some("Network.loadingFinished") => {
                        super::netidle::track_done(&net_track_rd, &val)
                    }
                    Some("Network.loadingFailed") => {
                        if let Some(params) = val.get("params") {
                            super::netidle::track_failed_params(&net_track_rd, params);
                            let cancelled = params
                                .get("canceled")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            if !cancelled {
                                let err = params
                                    .get("errorText")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("load failed");
                                let rtype = params
                                    .get("type")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Resource");
                                push_diagnostic(
                                    &diagnostics,
                                    "network",
                                    "error",
                                    format!("{rtype} failed: {err}"),
                                );
                            }
                        }
                    }
                    Some("Network.responseReceived") => {
                        if let Some(resp) = val.pointer("/params/response")
                            && let Some(status) = resp.get("status").and_then(|v| v.as_u64())
                            && status >= 400
                        {
                            let url = resp.get("url").and_then(|v| v.as_str()).unwrap_or("");
                            let lvl = if status >= 500 { "error" } else { "http_error" };
                            push_diagnostic(
                                &diagnostics,
                                "network",
                                lvl,
                                format!("HTTP {status} {url}"),
                            );
                        }
                    }
                    _ => {}
                }
            }
            if let Ok(mut map) = pending_rd.lock() {
                for (_, tx) in map.drain() {
                    let _ = tx.send(Err(PrimeCortexError::Tool(
                        "browser cdp socket closed".into(),
                    )));
                }
            }
        });

        Arc::new(Self {
            out_tx,
            pending,
            next_id,
            net_track,
            tasks: [write_task, read_task],
        })
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.tasks[0].abort();
        self.tasks[1].abort();
    }
}
