//! Shared CDP connection constructor: the transport-agnostic
//! reader task (request/response dispatch, Fetch SSRF guard
//! replies, screencast frames, diagnostics) over a text stream.
//! Split out of `conn.rs` (B6) so the WebSocket constructor and
//! the pipe constructor share exactly one reader implementation.
use super::*;

impl CdpConn {
    /// Shared constructor over a text-message stream (WebSocket text
    /// frames, or NUL-split pipe messages) plus the writer task that
    /// drains `out_tx`. The reader is transport-agnostic; pipe
    /// sessions additionally carry a flattened `session_id` (set via
    /// [`CdpConn::set_session_id`] after `Target.attachToTarget`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_stream<S>(
        out_tx: mpsc::UnboundedSender<String>,
        write_task: tokio::task::JoinHandle<()>,
        stream: S,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
        policy: super::fetch_policy::FetchPolicy,
    ) -> Arc<Self>
    where
        S: StreamExt<Item = String> + Send + 'static,
    {
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<serde_json::Value>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let pending_rd = Arc::clone(&pending);
        let ack_tx = out_tx.clone();
        // The reader shares the session's live flag: it loads it on
        // every `Fetch.requestPaused`, so flips after spawn apply.
        // The session's exact-origin allowlist rides along the same
        // way (fixed at launch, re-cloned on every tab re-attach).
        let allow_private_fetch_rd = Arc::clone(&allow_private_fetch);
        let allowlist_rd = Arc::clone(&private_allowlist);
        let policy_rd = policy.clone();
        let downloads_rd = policy_rd.downloads_list();
        let next_id = Arc::new(AtomicU64::new(1));
        let net_track = Arc::new(super::netidle::NetTrack::default());
        let net_track_rd = Arc::clone(&net_track);
        let ack_next_id = Arc::clone(&next_id);
        let mut stream = Box::pin(stream);
        let read_task = tokio::spawn(async move {
            let mut seq: u64 = 0;
            while let Some(txt) = stream.next().await {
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
                            let mut ack = serde_json::json!({
                                "id": ack_id,
                                "method": "Page.screencastFrameAck",
                                "params": { "sessionId": sid }
                            });
                            // Pipe transport: replies must ride the
                            // flattened session they answer to.
                            if let Some(sess) = val.get("sessionId") {
                                ack["sessionId"] = sess.clone();
                            }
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
                        // Site permission (row B4): main documents of
                        // private agent sessions follow the Browse
                        // verdict for every hop — redirects and
                        // click-away navigations included. On `Ask`
                        // the request fails and a prompt runs in the
                        // background; its durable answer lets the
                        // agent's retry through. Subresources of an
                        // allowed page are not host-gated (they ride
                        // the page the person/the agent already
                        // approved), only the SSRF guard applies.
                        let resource_type = params
                            .get("resourceType")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let is_document = resource_type == "Document"
                            || params.pointer("/request/method").and_then(|v| v.as_str())
                                == Some("GET")
                                && params.get("frameId").is_some()
                                && !url.is_empty()
                                && resource_type.is_empty();
                        let mut site_block = false;
                        if is_document {
                            match policy_rd.document_verdict(url) {
                                crate::builtins::browser_data::Verdict::Allow => {}
                                crate::builtins::browser_data::Verdict::Block => site_block = true,
                                crate::builtins::browser_data::Verdict::Ask => {
                                    site_block = true;
                                    if let (Some(store), true) =
                                        (policy_rd.store(), !policy_rd.session_id().is_empty())
                                    {
                                        let host = crate::builtins::browser_data::host_of(url);
                                        let sid = policy_rd.session_id().to_owned();
                                        let full = policy_rd.full_access();
                                        tokio::spawn(async move {
                                            let _ = crate::builtins::browser_perm::check_slot(
                                                &store,
                                                &sid,
                                                "browse",
                                                &host,
                                                &format!("Open {host}"),
                                                full,
                                            )
                                            .await;
                                        });
                                    }
                                }
                            }
                        }
                        // Live shared flag (loaded per request): a
                        // flip on the session applies here immediately.
                        let allow_private = allow_private_fetch_rd.load(Ordering::Acquire);
                        let verdict = if site_block {
                            crate::builtins::browser_guard::FetchVerdict::Block
                        } else {
                            crate::builtins::browser_guard::fetch_verdict_for(
                                url,
                                allow_private,
                                &allowlist_rd,
                            )
                        };
                        let reply_id = ack_next_id.fetch_add(1, Ordering::Relaxed);
                        let mut reply = match verdict {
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
                        // Pipe transport: the Fetch reply must ride
                        // the flattened session of the paused request.
                        if let Some(sess) = val.get("sessionId") {
                            reply["sessionId"] = sess.clone();
                        }
                        let _ = ack_tx.send(reply.to_string());
                    }
                    Some("Page.downloadWillBegin") => {
                        // Downloads (row B3/B4): record the begin;
                        // the session enables Browser.setDownloadBehavior
                        // with the folder from the store, and the
                        // Download permission is checked when the
                        // download is initiated through a tool.
                        if let Some(params) = val.get("params")
                            && let Ok(mut list) = downloads_rd.lock()
                        {
                            list.push(serde_json::json!({
                                "guid": params.get("guid").and_then(|v| v.as_str()).unwrap_or(""),
                                "url": params.get("url").and_then(|v| v.as_str()).unwrap_or(""),
                                "suggestedFilename": params.get("suggestedFilename").and_then(|v| v.as_str()).unwrap_or(""),
                                "state": "inProgress",
                            }));
                            while list.len() > 20 {
                                list.remove(0);
                            }
                        }
                    }
                    Some("Page.downloadProgress") => {
                        if let Some(params) = val.get("params")
                            && let (Some(guid), Some(state)) = (
                                params.get("guid").and_then(|v| v.as_str()),
                                params.get("state").and_then(|v| v.as_str()),
                            )
                            && let Ok(mut list) = downloads_rd.lock()
                        {
                            for rec in list.iter_mut() {
                                if rec["guid"] == guid {
                                    rec["state"] = serde_json::json!(state);
                                }
                            }
                        }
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
            session_id: Arc::new(Mutex::new(None)),
        })
    }
}
