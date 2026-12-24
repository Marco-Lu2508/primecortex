//! CDP call/fire dispatch and the standard base64 decoder.
use super::*;

impl CdpConn {
    /// Current flattened pipe session id, if this connection was
    /// attached to a target over the pipe transport.
    fn current_session_id(&self) -> Option<String> {
        self.session_id.lock().ok().and_then(|guard| guard.clone())
    }

    /// Set (or clear, with `None`) the flattened pipe session id
    /// that page-level [`CdpConn::call`]/[`CdpConn::fire`] ride.
    pub(crate) fn set_session_id(&self, session_id: Option<String>) {
        if let Some((base, tx)) = &self.base
            && let Some(tx) = tx.upgrade()
            && let Ok(mut forks) = base.forks.lock()
        {
            forks.retain(|_, other| !other.same_channel(&tx));
            if let Some(id) = &session_id {
                forks.insert(id.clone(), tx);
            }
        }
        if let Ok(mut guard) = self.session_id.lock() {
            *guard = session_id;
        }
    }

    /// Render one CDP request, tagging it with `session` when given
    /// (flattened pipe mode; WebSocket mode passes `None`).
    fn build_request(
        id: u64,
        method: &str,
        params: serde_json::Value,
        session: Option<&str>,
    ) -> String {
        let mut req = serde_json::json!({ "id": id, "method": method, "params": params });
        if let Some(session_id) = session {
            req["sessionId"] = serde_json::Value::String(session_id.to_owned());
        }
        req.to_string()
    }

    /// Fire-and-forget CDP command (used for <1ms mouse/keyboard/scroll input).
    pub(crate) fn fire(&self, method: &str, params: serde_json::Value) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let session = self.current_session_id();
        let req = Self::build_request(id, method, params, session.as_deref());
        self.out_tx
            .send(req)
            .map_err(|_| PrimeCortexError::Tool(format!("browser cdp closed sending {method}")))
    }

    /// Request/response CDP call (concurrent-safe, never blocks fire-and-forget inputs).
    pub(crate) async fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let session = self.current_session_id();
        self.call_scoped(session, method, params).await
    }

    /// Browser-level CDP call (never tagged with the page session):
    /// `Target.*`, `Browser.getVersion` over the pipe transport.
    pub(crate) async fn call_browser(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        // Answers without a session arrive at the pipe itself.
        let conn = self.base.as_ref().map_or(self, |(base, _)| base);
        conn.call_scoped(None, method, params).await
    }

    /// [`CdpConn::call`] explicitly scoped to a flattened session id
    /// (OOPIF attaches over the pipe transport).
    pub(crate) async fn call_in_session(
        &self,
        session_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let conn = self.base.as_ref().map_or(self, |(base, _)| base);
        conn.call_scoped(Some(session_id.to_owned()), method, params)
            .await
    }

    async fn call_scoped(
        &self,
        session: Option<String>,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self
                .pending
                .lock()
                .map_err(|_| PrimeCortexError::Tool("browser cdp pending lock poisoned".into()))?;
            map.insert(id, tx);
        }
        let req = Self::build_request(id, method, params, session.as_deref());
        if self.out_tx.send(req).is_err() {
            if let Ok(mut map) = self.pending.lock() {
                map.remove(&id);
            }
            return Err(PrimeCortexError::Tool(format!(
                "browser cdp send {method}: socket closed"
            )));
        }
        match tokio::time::timeout(Duration::from_secs(20), rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(PrimeCortexError::Tool(format!(
                "browser cdp {method}: response dropped"
            ))),
            Err(_) => {
                if let Ok(mut map) = self.pending.lock() {
                    map.remove(&id);
                }
                Err(PrimeCortexError::Tool(format!(
                    "browser cdp timeout waiting for {method}"
                )))
            }
        }
    }
}

pub(crate) fn decode_base64_std_pub(input: &str) -> Result<Vec<u8>> {
    decode_base64_std(input)
}

pub(crate) fn decode_base64_std(input: &str) -> Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let a = val(chunk[0]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
        let b = val(chunk[1]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            let c = val(chunk[2]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 && chunk[3] != b'=' {
                let d =
                    val(chunk[3]).ok_or_else(|| PrimeCortexError::Tool("invalid base64".into()))?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}
