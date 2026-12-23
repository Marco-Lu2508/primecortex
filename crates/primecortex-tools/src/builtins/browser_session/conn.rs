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
        self.tasks[0].abort();
        self.tasks[1].abort();
    }
}
