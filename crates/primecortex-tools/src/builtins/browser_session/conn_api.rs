//! CDP call/fire dispatch and the standard base64 decoder.
use super::*;

impl CdpConn {
    /// Fire-and-forget CDP command (used for <1ms mouse/keyboard/scroll input).
    pub(crate) fn fire(&self, method: &str, params: serde_json::Value) -> Result<()> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let req = serde_json::json!({ "id": id, "method": method, "params": params });
        self.out_tx
            .send(req.to_string())
            .map_err(|_| PrimeCortexError::Tool(format!("browser cdp closed sending {method}")))
    }

    /// Request/response CDP call (concurrent-safe, never blocks fire-and-forget inputs).
    pub(crate) async fn call(
        &self,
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
        let req = serde_json::json!({ "id": id, "method": method, "params": params });
        if self.out_tx.send(req.to_string()).is_err() {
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
