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
    /// Flattened pipe session id (`Target.attachToTarget` result) for
    /// the pipe transport; `None` on WebSocket connections, where
    /// each target has its own socket and messages carry no session.
    pub(crate) session_id: Arc<Mutex<Option<String>>>,
    /// Connections of other tabs that ride on this pipe, by session.
    pub(crate) forks: Forks,
    /// Set on such a connection: the pipe it rides on, and where that
    /// one delivers its messages. Weak, so the connection ends when the
    /// pipe drops the route because the tab is gone.
    pub(crate) base: Option<(Arc<CdpConn>, mpsc::WeakUnboundedSender<String>)>,
}

pub(crate) type Forks = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<String>>>>;

impl CdpConn {
    /// A connection for another tab over the pipe of `base`. It is bound
    /// to its tab with [`pipe_attach_to_target`].
    pub(crate) fn fork(
        base: &Arc<Self>,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
        policy: super::fetch_policy::FetchPolicy,
    ) -> Arc<Self> {
        let base = base.base.as_ref().map_or(base, |(b, _)| b);
        let (tx, rx) = mpsc::unbounded_channel::<String>();
        let messages = futures::stream::unfold(rx, |mut rx| async move {
            let text = rx.recv().await?;
            Some((text, rx))
        });
        let mut conn = Self::spawn_stream(
            base.out_tx.clone(),
            tokio::spawn(async {}),
            messages,
            frame_tx,
            meta_tx,
            diagnostics,
            allow_private_fetch,
            private_allowlist,
            policy,
        );
        if let Some(conn) = Arc::get_mut(&mut conn) {
            conn.base = Some((Arc::clone(base), tx.downgrade()));
        }
        // Until the session is known.
        let place = format!("new-{}", base.next_id.fetch_add(1, Ordering::Relaxed));
        if let Ok(mut forks) = base.forks.lock() {
            forks.insert(place, tx);
        }
        conn
    }
}

/// Hand a message to the connection of the tab it belongs to. Returns
/// `false` when it is for the pipe's own tab.
pub(crate) fn route_to_fork(forks: &Forks, val: &serde_json::Value, text: &str) -> bool {
    let Ok(mut forks) = forks.lock() else {
        return false;
    };
    if forks.is_empty() {
        return false;
    }
    // The tab was closed: its connection ends.
    if val["method"] == "Target.detachedFromTarget"
        && let Some(gone) = val.pointer("/params/sessionId").and_then(|v| v.as_str())
        && forks.remove(gone).is_some()
    {
        return true;
    }
    let Some(tx) = val["sessionId"].as_str().and_then(|s| forks.get(s)) else {
        return false;
    };
    let _ = tx.send(text.to_owned());
    true
}

impl CdpConn {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn spawn(
        ws: CdpWs,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
    ) -> Arc<Self> {
        Self::spawn_with_policy(
            ws,
            frame_tx,
            meta_tx,
            diagnostics,
            allow_private_fetch,
            private_allowlist,
            super::fetch_policy::FetchPolicy::default(),
        )
    }

    /// Read a tab's socket under the given site/download policy.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_policy(
        ws: CdpWs,
        frame_tx: watch::Sender<Option<Arc<BrowserScreencastPacket>>>,
        meta_tx: watch::Sender<BrowserPageMeta>,
        diagnostics: Arc<Mutex<std::collections::VecDeque<BrowserDiagnosticEntry>>>,
        allow_private_fetch: AllowPrivateFetch,
        private_allowlist: Arc<PrivateOriginAllowlist>,
        policy: super::fetch_policy::FetchPolicy,
    ) -> Arc<Self> {
        let (mut ws_sink, ws_stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let write_task = tokio::spawn(async move {
            while let Some(txt) = out_rx.recv().await {
                if ws_sink.send(Message::Text(txt.into())).await.is_err() {
                    break;
                }
            }
        });
        let text_stream = ws_stream.filter_map(|msg| async move {
            match msg {
                Ok(Message::Text(t)) => Some(t.to_string()),
                _ => None,
            }
        });
        Self::spawn_stream(
            out_tx,
            write_task,
            text_stream,
            frame_tx,
            meta_tx,
            diagnostics,
            allow_private_fetch,
            private_allowlist,
            policy,
        )
    }
}

impl CdpConn {
    /// Whether the peer closed the connection.
    pub(crate) fn is_closed(&self) -> bool {
        self.tasks[1].is_finished()
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.set_session_id(None);
        self.tasks[0].abort();
        self.tasks[1].abort();
    }
}
