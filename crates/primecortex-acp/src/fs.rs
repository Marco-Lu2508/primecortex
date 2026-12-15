//! Host-filesystem callbacks (`fs/read_text_file`, `fs/write_text_file`):
//! the sibling of the permission round-trip.
//!
//! When the ACP host advertises filesystem capabilities in its
//! `initialize` request (`clientCapabilities.fs.readTextFile` /
//! `writeTextFile`), the agent delegates `fs.read`/`fs.write` tool
//! calls to the host over the same wire: it sends an agent→client
//! request and awaits the answer. When the host does **not**
//! advertise them (the common case today — Dirigent does not yet),
//! tools run locally exactly as before. The host contract (ACP v1
//! wire shape — field names matter, SDK clients deserialize
//! strictly):
//!
//! - `fs/read_text_file` params `{ path, sessionId }` → `{ content }`
//!   (or a JSON-RPC error, surfaced to the model as a tool error).
//! - `fs/write_text_file` params `{ path, sessionId, content }` → `{}`
//!   (or an error).
//!
//! Honest limits: paths are normalized lexically and confined to
//! the session cwd (plus explicit extra roots configured on the
//! bridge) before any host round-trip; deeper host-side policy
//! (symlinks on the host) remains the host's responsibility. Only
//! `fs.read`/`fs.write` delegate (`fs.edit` stays local — it needs
//! read-modify-write atomicity the two-call round-trip cannot
//! guarantee), and the in-process fallback without a wire is always
//! local tools.
//! Waiters are bounded by a call timeout and are removed from the
//! pending table on answer, timeout, session cancel/close/delete,
//! wire EOF, or caller-future drop (a RAII guard) — no leaks.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::oneshot;

/// Lexically normalize `path`: collapse `.`/`..` components without
/// touching the filesystem (no symlink resolution).
#[must_use]
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let absolute = path.is_absolute();
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let last_is_normal =
                    matches!(out.components().next_back(), Some(Component::Normal(_)));
                if last_is_normal {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve a host-fs tool path against the session `cwd`, normalize
/// it lexically, and confine it to the session cwd or one of
/// `extra_roots` (all normalized the same way). Returns the confined
/// absolute-style path string for the wire, or an error when the
/// path escapes every allowed root.
pub fn confine_host_path(cwd: &str, path: &str, extra_roots: &[PathBuf]) -> Result<String> {
    let joined = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        Path::new(cwd).join(path)
    };
    let normalized = normalize_lexical(&joined);
    // CLI-31 defence in depth: drop empty roots (an empty cwd
    // normalizes to an empty path, and every path satisfies
    // `starts_with("")` — such a root would confine nothing).
    let roots: Vec<PathBuf> = std::iter::once(Path::new(cwd))
        .chain(extra_roots.iter().map(|r| r.as_path()))
        .map(normalize_lexical)
        .filter(|r| !r.as_os_str().is_empty())
        .collect();
    if roots.iter().any(|r| normalized.starts_with(r)) {
        Ok(normalized.to_string_lossy().replace('\\', "/"))
    } else {
        Err(PrimeCortexError::InvalidInput(format!(
            "host-fs path {path:?} resolves outside the session cwd and extra roots; refusing"
        )))
    }
}

/// Shared host-fs bridge handle (one per server).
pub type SharedHostFs = Arc<HostFsBridge>;

/// Pending host-fs waiter answer: the host's `result` object or its
/// error message.
pub enum FsAnswer {
    /// Host returned a result object.
    Ok(serde_json::Value),
    /// Host returned a JSON-RPC error.
    Err(String),
}

/// Wire bridge for host-fs callbacks: owns the pending-waiter table
/// and the capability flags learned at `initialize`.
pub struct HostFsBridge {
    pending: StdMutex<HashMap<String, (String, oneshot::Sender<FsAnswer>)>>,
    counter: std::sync::atomic::AtomicU64,
    wire: StdMutex<Option<crate::server::WireWriter>>,
    read_advertised: StdMutex<bool>,
    write_advertised: StdMutex<bool>,
    call_timeout: StdMutex<std::time::Duration>,
    /// Explicit extra roots (besides each session cwd) that
    /// host-fs paths may resolve under. Set by the server builder.
    extra_roots: StdMutex<Vec<PathBuf>>,
}

/// Default bound for one host-fs round-trip. A host that never
/// answers must not hang the (single, gate-serialized) turn — and
/// with it the whole ACP instance — forever.
pub const DEFAULT_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// RAII cleanup for one pending waiter: removed from the table when
/// the awaiting future is dropped (core cancels a tool dispatch by
/// dropping its future) or when the call times out — paths where
/// `resolve` never runs. Disarmed once the answer arrived (the
/// entry is already gone then; removal would be a no-op anyway).
struct PendingGuard {
    bridge: Arc<HostFsBridge>,
    request_id: String,
    armed: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.armed {
            self.bridge.remove_pending(&self.request_id);
        }
    }
}

impl HostFsBridge {
    /// A bridge with no wire and no advertised capabilities (local tools).
    #[must_use]
    pub fn new() -> Self {
        Self {
            pending: StdMutex::new(HashMap::new()),
            counter: std::sync::atomic::AtomicU64::new(0),
            wire: StdMutex::new(None),
            read_advertised: StdMutex::new(false),
            write_advertised: StdMutex::new(false),
            call_timeout: StdMutex::new(DEFAULT_CALL_TIMEOUT),
            extra_roots: StdMutex::new(Vec::new()),
        }
    }

    /// Set the explicit extra roots host-fs paths may resolve under
    /// (in addition to each session's cwd).
    pub fn set_extra_roots(&self, roots: Vec<String>) {
        let parsed: Vec<PathBuf> = roots
            .into_iter()
            .map(|r| normalize_lexical(Path::new(r.trim())))
            .filter(|r| !r.as_os_str().is_empty())
            .collect();
        match self.extra_roots.lock() {
            Ok(mut guard) => *guard = parsed,
            Err(poisoned) => *poisoned.into_inner() = parsed,
        }
    }

    /// Current extra roots.
    #[must_use]
    pub fn extra_roots(&self) -> Vec<PathBuf> {
        match self.extra_roots.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Bound one host-fs round-trip (tests use short values; `0`
    /// restores a zero timeout — callers should pass a real bound).
    pub fn set_call_timeout(&self, timeout: std::time::Duration) {
        match self.call_timeout.lock() {
            Ok(mut guard) => *guard = timeout,
            Err(poisoned) => *poisoned.into_inner() = timeout,
        }
    }

    fn call_timeout(&self) -> std::time::Duration {
        match self.call_timeout.lock() {
            Ok(guard) => *guard,
            Err(poisoned) => *poisoned.into_inner(),
        }
    }

    /// Remove one pending waiter (if present), discarding its
    /// sender: the awaiting side observes a dropped waiter. Used by
    /// the RAII `PendingGuard`.
    fn remove_pending(&self, request_id: &str) {
        match self.pending.lock() {
            Ok(mut guard) => {
                guard.remove(request_id);
            }
            Err(poisoned) => {
                poisoned.into_inner().remove(request_id);
            }
        }
    }

    /// Number of live pending waiters (leak diagnostics/tests).
    #[must_use]
    pub fn pending_count(&self) -> usize {
        match self.pending.lock() {
            Ok(guard) => guard.len(),
            Err(poisoned) => poisoned.into_inner().len(),
        }
    }

    /// Answer every pending waiter of `session_id` with an error
    /// and remove them (session cancel/close/delete paths: the
    /// awaiting tool call fails instead of hanging/leaking).
    pub fn drop_pending_for(&self, session_id: &str) {
        let drained: Vec<oneshot::Sender<FsAnswer>> = {
            let mut guard = match self.pending.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            let keys: Vec<String> = guard
                .iter()
                .filter(|(_, (sid, _))| sid == session_id)
                .map(|(key, _)| key.clone())
                .collect();
            keys.iter()
                .filter_map(|key| guard.remove(key))
                .map(|(_, sender)| sender)
                .collect()
        };
        for sender in drained {
            let _ = sender.send(FsAnswer::Err(
                "host fs waiter cancelled (session cancelled/closed/deleted)".to_owned(),
            ));
        }
    }

    /// Detach the wire and answer every pending waiter with an
    /// error (transport EOF: no answer can arrive anymore).
    pub fn clear_wire(&self) {
        match self.wire.lock() {
            Ok(mut guard) => *guard = None,
            Err(poisoned) => *poisoned.into_inner() = None,
        }
        let drained: Vec<oneshot::Sender<FsAnswer>> = {
            let mut guard = match self.pending.lock() {
                Ok(guard) => guard,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.drain().map(|(_, (_, sender))| sender).collect()
        };
        for sender in drained {
            let _ = sender.send(FsAnswer::Err(
                "host fs waiter dropped (wire closed)".to_owned(),
            ));
        }
    }

    /// Attach the wire writer (stdio transport / test recorder).
    pub fn set_wire(&self, writer: crate::server::WireWriter) {
        match self.wire.lock() {
            Ok(mut guard) => *guard = Some(writer),
            Err(poisoned) => *poisoned.into_inner() = Some(writer),
        }
    }

    fn wire(&self) -> Option<crate::server::WireWriter> {
        match self.wire.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    /// Record the capabilities the host advertised at `initialize`
    /// (`clientCapabilities.fs.{readTextFile,writeTextFile}`).
    pub fn note_client_capabilities(&self, params: &serde_json::Value) {
        let read = params
            .pointer("/clientCapabilities/fs/readTextFile")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let write = params
            .pointer("/clientCapabilities/fs/writeTextFile")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        match self.read_advertised.lock() {
            Ok(mut g) => *g = read,
            Err(p) => *p.into_inner() = read,
        }
        match self.write_advertised.lock() {
            Ok(mut g) => *g = write,
            Err(p) => *p.into_inner() = write,
        }
    }

    /// Whether the host advertised `fs/read_text_file`.
    #[must_use]
    pub fn read_advertised(&self) -> bool {
        match self.read_advertised.lock() {
            Ok(g) => *g,
            Err(p) => *p.into_inner(),
        }
    }

    /// Whether the host advertised `fs/write_text_file`.
    #[must_use]
    pub fn write_advertised(&self) -> bool {
        match self.write_advertised.lock() {
            Ok(g) => *g,
            Err(p) => *p.into_inner(),
        }
    }

    /// Resolve one pending fs waiter from a wire response frame.
    /// Returns whether a waiter matched (permission waiters are
    /// resolved separately by the server).
    pub fn resolve(&self, resp: &serde_json::Value) -> bool {
        let Some(id) = resp.get("id").and_then(|v| v.as_str()) else {
            return false;
        };
        let entry = match self.pending.lock() {
            Ok(mut guard) => guard.remove(id),
            Err(poisoned) => poisoned.into_inner().remove(id),
        };
        let Some((_, sender)) = entry else {
            return false;
        };
        let answer = if let Some(error) = resp.get("error") {
            let message = error
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("host fs error")
                .to_owned();
            FsAnswer::Err(message)
        } else {
            FsAnswer::Ok(resp.get("result").cloned().unwrap_or(serde_json::json!({})))
        };
        sender.send(answer).is_ok()
    }

    async fn call_host(
        self: &Arc<Self>,
        session_id: &str,
        method: &str,
        params: serde_json::Value,
    ) -> Result<FsAnswer> {
        let Some(writer) = self.wire() else {
            return Err(PrimeCortexError::Unsupported(
                "host fs: no wire attached (local tools apply)".to_owned(),
            ));
        };
        let n = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            + 1;
        let request_id = format!("pc-fs-{n}");
        let (sender, receiver) = oneshot::channel();
        match self.pending.lock() {
            Ok(mut guard) => {
                guard.insert(request_id.clone(), (session_id.to_owned(), sender));
            }
            Err(poisoned) => {
                poisoned
                    .into_inner()
                    .insert(request_id.clone(), (session_id.to_owned(), sender));
            }
        }
        // RAII: whichever path leaves without an answer (timeout
        // below, or this future dropped by a cancelled dispatch),
        // the pending entry is removed on drop — no leaked waiters.
        let mut guard = PendingGuard {
            bridge: Arc::clone(self),
            request_id: request_id.clone(),
            armed: true,
        };
        writer(serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        }));
        match tokio::time::timeout(self.call_timeout(), receiver).await {
            Ok(Ok(answer)) => {
                guard.armed = false;
                Ok(answer)
            }
            Ok(Err(_)) => Err(PrimeCortexError::Tool(format!(
                "host fs {method}: waiter dropped (session ended?)"
            ))),
            Err(_elapsed) => Err(PrimeCortexError::Tool(format!(
                "host fs {method}: timed out after {:?} waiting for host answer",
                self.call_timeout()
            ))),
        }
    }

    /// `fs/read_text_file` on the host for `absolute_path`.
    pub async fn read_text_file(
        self: &Arc<Self>,
        session_id: &str,
        absolute_path: &str,
    ) -> Result<String> {
        match self
            .call_host(
                session_id,
                "fs/read_text_file",
                // ACP v1 wire shape: `path` (the absolute host path),
                // never `absolutePath` — strict SDK clients fail to
                // deserialize the latter (Dirigent audit H2).
                serde_json::json!({ "path": absolute_path, "sessionId": session_id }),
            )
            .await?
        {
            FsAnswer::Ok(result) => result
                .get("content")
                .and_then(|c| c.as_str())
                .map(str::to_owned)
                .ok_or_else(|| {
                    PrimeCortexError::Tool(format!(
                        "host fs/read_text_file result missing `content`: {result}"
                    ))
                }),
            FsAnswer::Err(message) => Err(PrimeCortexError::Tool(format!(
                "host fs/read_text_file failed: {message}"
            ))),
        }
    }

    /// `fs/write_text_file` on the host.
    pub async fn write_text_file(
        self: &Arc<Self>,
        session_id: &str,
        absolute_path: &str,
        content: &str,
    ) -> Result<()> {
        match self
            .call_host(
                session_id,
                "fs/write_text_file",
                serde_json::json!({ "path": absolute_path, "sessionId": session_id, "content": content }),
            )
            .await?
        {
            FsAnswer::Ok(_) => Ok(()),
            FsAnswer::Err(message) => Err(PrimeCortexError::Tool(format!(
                "host fs/write_text_file failed: {message}"
            ))),
        }
    }
}

impl Default for HostFsBridge {
    fn default() -> Self {
        Self::new()
    }
}

/// `fs.read` wrapper: delegates to `fs/read_text_file` on the host
/// when advertised (and wired), else runs the local tool. The
/// advertised definition is the local tool's own (stable surface);
/// the delegate/local fork happens at dispatch time inside `run`.
pub struct HostDelegatingReadTool {
    inner: Arc<dyn Tool>,
    bridge: SharedHostFs,
}

impl HostDelegatingReadTool {
    /// Wrap a local `fs.read` implementation.
    #[must_use]
    pub fn new(inner: Arc<dyn Tool>, bridge: SharedHostFs) -> Self {
        Self { inner, bridge }
    }
}

#[async_trait]
impl Tool for HostDelegatingReadTool {
    fn definition(&self) -> ToolDefinition {
        self.inner.definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        if self.bridge.read_advertised() {
            let path = arguments
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("requires string argument `path`".to_owned())
                })?;
            // Confined before the wire: normalized lexically and
            // restricted to the session cwd (+ explicit extra roots).
            let absolute = confine_host_path(&ctx.cwd, path, &self.bridge.extra_roots())?;
            let text = self
                .bridge
                .read_text_file(&ctx.session_id, &absolute)
                .await?;
            return Ok(ToolOutput::ok(
                serde_json::json!({ "path": path, "content": text, "via": "host-fs" }),
            ));
        }
        self.inner.run(ctx, arguments).await
    }
}

/// `fs.write` wrapper: delegates to `fs/write_text_file` when
/// advertised, else the local tool (atomic write, parents created).
pub struct HostDelegatingWriteTool {
    inner: Arc<dyn Tool>,
    bridge: SharedHostFs,
}

impl HostDelegatingWriteTool {
    /// Wrap a local `fs.write` implementation.
    #[must_use]
    pub fn new(inner: Arc<dyn Tool>, bridge: SharedHostFs) -> Self {
        Self { inner, bridge }
    }
}

#[async_trait]
impl Tool for HostDelegatingWriteTool {
    fn definition(&self) -> ToolDefinition {
        self.inner.definition()
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        if self.bridge.write_advertised() {
            let path = arguments
                .get("path")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("requires string argument `path`".to_owned())
                })?;
            let content = arguments
                .get("content")
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    PrimeCortexError::InvalidInput("requires string argument `content`".to_owned())
                })?;
            let absolute = confine_host_path(&ctx.cwd, path, &self.bridge.extra_roots())?;
            self.bridge
                .write_text_file(&ctx.session_id, &absolute, content)
                .await?;
            return Ok(ToolOutput::ok(
                serde_json::json!({ "path": path, "bytes": content.len(), "via": "host-fs" }),
            ));
        }
        self.inner.run(ctx, arguments).await
    }
}

/// Wrap `inner`'s `fs.read`/`fs.write` (when present) in
/// host-delegating tools. Every other tool passes through
/// unchanged; definitions stay byte-identical because the wrappers
/// advertise the inner tool's own definition.
#[must_use]
pub fn registry_with_host_fs(inner: Arc<ToolRegistry>, bridge: SharedHostFs) -> Arc<ToolRegistry> {
    let mut reg = ToolRegistry::new();
    // Re-register every inner tool by name through dispatch adapters
    // would lose their definitions; instead clone the map entries via
    // `get` where present and fall back to the built-ins for fs.*.
    for def in inner.definitions() {
        if let Some(tool) = inner.get(&def.name) {
            reg.register(tool);
        }
    }
    if let Some(local) = inner
        .get("fs.read")
        .or_else(|| Some(Arc::new(primecortex_tools::builtins::ReadFileTool) as Arc<dyn Tool>))
    {
        reg.register_replacing(
            "fs.read",
            Arc::new(HostDelegatingReadTool::new(local, Arc::clone(&bridge))),
        );
    }
    if let Some(local) = inner
        .get("fs.write")
        .or_else(|| Some(Arc::new(primecortex_tools::builtins::WriteFileTool) as Arc<dyn Tool>))
    {
        reg.register_replacing(
            "fs.write",
            Arc::new(HostDelegatingWriteTool::new(local, Arc::clone(&bridge))),
        );
    }
    Arc::new(reg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::{ReadFileTool, WriteFileTool};
    use primecortex_types::ToolCall;
    use std::sync::Mutex as StdMutex2;

    fn registry_with(bridge: SharedHostFs) -> Arc<ToolRegistry> {
        let mut reg = ToolRegistry::new();
        reg.register(Arc::new(ReadFileTool));
        reg.register(Arc::new(WriteFileTool));
        registry_with_host_fs(Arc::new(reg), bridge)
    }

    /// Fake host: answers fs requests over the recorded wire.
    fn fake_host(
        bridge: &SharedHostFs,
        files: Arc<StdMutex2<HashMap<String, String>>>,
    ) -> Arc<StdMutex2<Vec<serde_json::Value>>> {
        let seen: Arc<StdMutex2<Vec<serde_json::Value>>> = Arc::new(StdMutex2::new(Vec::new()));
        let seen_writer = Arc::clone(&seen);
        let files_writer = Arc::clone(&files);
        let bridge_writer = Arc::clone(bridge);
        bridge.set_wire(Arc::new(move |frame| {
            if let Ok(mut guard) = seen_writer.lock() {
                guard.push(frame.clone());
            }
            let Some(method) = frame.get("method").and_then(|m| m.as_str()) else {
                return;
            };
            let Some(id) = frame.get("id").cloned() else {
                return;
            };
            let params = frame
                .get("params")
                .cloned()
                .unwrap_or(serde_json::json!({}));
            let result = if method == "fs/read_text_file" {
                let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let content = files_writer
                    .lock()
                    .ok()
                    .and_then(|g| g.get(path).cloned())
                    .unwrap_or_default();
                serde_json::json!({ "content": content })
            } else if method == "fs/write_text_file" {
                let path = params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let content = params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                if let Ok(mut guard) = files_writer.lock() {
                    guard.insert(path, content);
                }
                serde_json::json!({})
            } else {
                serde_json::json!({})
            };
            let response = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "result": result,
            });
            let _ = bridge_writer.resolve(&response);
        }));
        seen
    }

    #[tokio::test]
    async fn host_fs_read_and_write_round_trip_against_fake_host() {
        let bridge: SharedHostFs = Arc::new(HostFsBridge::new());
        bridge.note_client_capabilities(&serde_json::json!({
            "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } }
        }));
        assert!(bridge.read_advertised());
        assert!(bridge.write_advertised());

        let files: Arc<StdMutex2<HashMap<String, String>>> = Arc::new(StdMutex2::new(
            [("/ws/hosted.txt".to_owned(), "hosted body".to_owned())]
                .into_iter()
                .collect(),
        ));
        let seen = fake_host(&bridge, Arc::clone(&files));
        let reg = registry_with(Arc::clone(&bridge));
        let ctx = ToolContext {
            cwd: "/ws".to_owned(),
            session_id: "s1".to_owned(),
        };

        let read = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({ "path": "hosted.txt" }),
                },
            )
            .await
            .expect("host read");
        assert_eq!(read.content["content"], serde_json::json!("hosted body"));
        assert_eq!(read.content["via"], serde_json::json!("host-fs"));

        let written = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c2".to_owned(),
                    name: "fs.write".to_owned(),
                    arguments: serde_json::json!({ "path": "out.txt", "content": "written remotely" }),
                },
            )
            .await
            .expect("host write");
        assert_eq!(written.content["via"], serde_json::json!("host-fs"));
        {
            let guard = files.lock().expect("files");
            assert_eq!(
                guard.get("/ws/out.txt").map(String::as_str),
                Some("written remotely")
            );
        }
        let wire = seen.lock().expect("seen");
        assert!(
            wire.iter()
                .any(|f| f.get("method").and_then(|m| m.as_str()) == Some("fs/read_text_file"))
        );
        assert!(
            wire.iter()
                .any(|f| f.get("method").and_then(|m| m.as_str()) == Some("fs/write_text_file"))
        );
        // Wire shape (ACP v1): {path, sessionId} — never absolutePath.
        let read_frame = wire
            .iter()
            .find(|f| f.get("method").and_then(|m| m.as_str()) == Some("fs/read_text_file"))
            .expect("read frame");
        assert_eq!(
            read_frame.pointer("/params/path").and_then(|p| p.as_str()),
            Some("/ws/hosted.txt")
        );
        assert_eq!(
            read_frame
                .pointer("/params/sessionId")
                .and_then(|p| p.as_str()),
            Some("s1")
        );
        assert!(
            read_frame.pointer("/params/absolutePath").is_none(),
            "no absolutePath on the wire: {read_frame}"
        );
        let write_frame = wire
            .iter()
            .find(|f| f.get("method").and_then(|m| m.as_str()) == Some("fs/write_text_file"))
            .expect("write frame");
        assert_eq!(
            write_frame.pointer("/params/path").and_then(|p| p.as_str()),
            Some("/ws/out.txt")
        );
        assert_eq!(
            write_frame
                .pointer("/params/sessionId")
                .and_then(|p| p.as_str()),
            Some("s1")
        );
        assert!(
            write_frame.pointer("/params/absolutePath").is_none(),
            "no absolutePath on the wire: {write_frame}"
        );
    }

    #[tokio::test]
    async fn host_fs_waiter_timeout_cancel_and_drop_cleanup() {
        // Wire that records requests but never answers.
        let bridge: SharedHostFs = Arc::new(HostFsBridge::new());
        bridge.set_call_timeout(std::time::Duration::from_millis(60));
        bridge.set_wire(Arc::new(|_| {}));

        async fn wait_pending(bridge: &SharedHostFs, want: usize) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while bridge.pending_count() != want {
                assert!(
                    std::time::Instant::now() < deadline,
                    "pending={} want {want}",
                    bridge.pending_count()
                );
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        }

        // Timeout: the waiter is removed, the call errors honestly.
        let err = bridge
            .read_text_file("s1", "/ws/x.txt")
            .await
            .expect_err("never-answering host must time out");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert_eq!(
            bridge.pending_count(),
            0,
            "timeout must not leak the waiter"
        );

        // Session cancel path: drop_pending_for answers the waiter.
        let b = Arc::clone(&bridge);
        let handle = tokio::spawn(async move { b.read_text_file("s1", "/ws/y.txt").await });
        wait_pending(&bridge, 1).await;
        bridge.drop_pending_for("s1");
        let err = handle
            .await
            .expect("join")
            .expect_err("cancelled waiter errors");
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert_eq!(bridge.pending_count(), 0);

        // Dropped future (core cancels a dispatch by dropping it):
        // the RAII guard removes the pending entry.
        let b = Arc::clone(&bridge);
        let handle = tokio::spawn(async move { b.read_text_file("s1", "/ws/z.txt").await });
        wait_pending(&bridge, 1).await;
        handle.abort();
        let _ = handle.await;
        assert_eq!(bridge.pending_count(), 0, "dropped future must not leak");
    }

    #[tokio::test]
    async fn without_advertised_capability_tools_stay_local() {
        let bridge: SharedHostFs = Arc::new(HostFsBridge::new());
        // No capabilities noted: local path must be used (file on disk).
        let dir = std::env::temp_dir().join(format!("pc-hostfs-local-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("local.txt"), "local body").expect("seed");
        let reg = registry_with(Arc::clone(&bridge));
        let ctx = ToolContext {
            cwd: dir.to_string_lossy().into_owned(),
            session_id: "s1".to_owned(),
        };
        let read = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c1".to_owned(),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({ "path": "local.txt" }),
                },
            )
            .await
            .expect("local read");
        assert_eq!(read.content["content"], serde_json::json!("local body"));
        assert_eq!(
            read.content.get("via"),
            None,
            "local path must not claim host-fs: {read:?}"
        );
        let _ = FakeProvider::text_only("unused");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confine_host_path_normalizes_and_confines() {
        assert_eq!(
            confine_host_path("/ws", "a/../b.txt", &[]).expect("inside"),
            "/ws/b.txt"
        );
        assert_eq!(
            confine_host_path("/ws", "/ws/sub/x.txt", &[]).expect("abs inside"),
            "/ws/sub/x.txt"
        );
        for escape in [
            "../outside.txt",
            "a/../../outside.txt",
            "/etc/hosts",
            "/ws2/x.txt",
        ] {
            let err = confine_host_path("/ws", escape, &[]).expect_err("escape refused");
            assert!(err.to_string().contains("outside"), "{escape}: {err}");
        }
        // Explicit extra root admits its subtree only.
        let extra = vec![PathBuf::from("/shared")];
        assert_eq!(
            confine_host_path("/ws", "/shared/doc.md", &extra).expect("extra root"),
            "/shared/doc.md"
        );
        assert!(confine_host_path("/ws", "/shared/../etc/passwd", &extra).is_err());
    }

    /// CLI-31 (defence in depth): an empty session cwd must confine
    /// nothing — every path satisfies `starts_with("")`, so the empty
    /// root is dropped and the lookup fails instead of passing.
    #[test]
    fn confine_host_path_rejects_empty_cwd_root() {
        assert!(confine_host_path("", "/etc/hosts", &[]).is_err());
        assert!(confine_host_path("", "relative.txt", &[]).is_err());
        assert!(confine_host_path(".", "/etc/hosts", &[]).is_err());
        // A real extra root still admits its subtree for an empty cwd.
        let extra = vec![PathBuf::from("/shared")];
        assert_eq!(
            confine_host_path("", "/shared/doc.md", &extra).expect("extra root"),
            "/shared/doc.md"
        );
    }

    #[tokio::test]
    async fn host_fs_tools_refuse_paths_outside_session_cwd() {
        let bridge: SharedHostFs = Arc::new(HostFsBridge::new());
        bridge.note_client_capabilities(&serde_json::json!({
            "clientCapabilities": { "fs": { "readTextFile": true, "writeTextFile": true } }
        }));
        let files: Arc<StdMutex2<HashMap<String, String>>> = Arc::new(StdMutex2::new(
            [("/ws/inside.txt".to_owned(), "inside body".to_owned())]
                .into_iter()
                .collect(),
        ));
        let _seen = fake_host(&bridge, Arc::clone(&files));
        let reg = registry_with(Arc::clone(&bridge));
        let ctx = ToolContext {
            cwd: "/ws".to_owned(),
            session_id: "s1".to_owned(),
        };

        // Escape via `..` and via absolute path outside cwd: refused
        // before any host round-trip.
        for evil in ["../secret.txt", "/outside/secret.txt"] {
            let err = reg
                .dispatch(
                    &ctx,
                    &ToolCall {
                        id: "c1".to_owned(),
                        name: "fs.read".to_owned(),
                        arguments: serde_json::json!({ "path": evil }),
                    },
                )
                .await
                .expect_err("escape must be refused");
            assert!(err.to_string().contains("outside"), "{evil}: {err}");
        }
        let read = reg
            .dispatch(
                &ctx,
                &ToolCall {
                    id: "c2".to_owned(),
                    name: "fs.read".to_owned(),
                    arguments: serde_json::json!({ "path": "sub/../inside.txt" }),
                },
            )
            .await
            .expect("normalized inside path");
        assert_eq!(read.content["content"], serde_json::json!("inside body"));
    }
}
