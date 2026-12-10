//! Host-filesystem callbacks (`fs/read_text_file`, `fs/write_text_file`):
//! the sibling of the permission round-trip.
//!
//! When the ACP host advertises filesystem capabilities in its
//! `initialize` request (`clientCapabilities.fs.readTextFile` /
//! `writeTextFile`), the agent delegates `fs.read`/`fs.write` tool
//! calls to the host over the same wire: it sends an agent→client
//! request and awaits the answer. When the host does **not**
//! advertise them (the common case today — Dirigent does not yet),
//! tools run locally exactly as before. The host contract:
//!
//! - `fs/read_text_file` params `{ absolutePath }` → `{ content }`
//!   (or a JSON-RPC error, surfaced to the model as a tool error).
//! - `fs/write_text_file` params `{ absolutePath, content }` → `{}`
//!   (or an error).
//!
//! Honest limits: the callback carries absolute host paths (the
//! host's own confinement policy decides), only `fs.read`/`fs.write`
//! delegate (`fs.edit` stays local — it needs read-modify-write
//! atomicity the two-call round-trip cannot guarantee), and the
//! in-process fallback without a wire is always local tools.

use async_trait::async_trait;
use primecortex_tools::{Tool, ToolContext, ToolRegistry};
use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
use std::collections::HashMap;
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::oneshot;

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
        &self,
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
        writer(serde_json::json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": method,
            "params": params,
        }));
        match receiver.await {
            Ok(answer) => Ok(answer),
            Err(_) => Err(PrimeCortexError::Tool(format!(
                "host fs {method}: waiter dropped (session ended?)"
            ))),
        }
    }

    /// `fs/read_text_file` on the host for `absolute_path`.
    pub async fn read_text_file(&self, session_id: &str, absolute_path: &str) -> Result<String> {
        match self
            .call_host(
                session_id,
                "fs/read_text_file",
                serde_json::json!({ "absolutePath": absolute_path }),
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
        &self,
        session_id: &str,
        absolute_path: &str,
        content: &str,
    ) -> Result<()> {
        match self
            .call_host(
                session_id,
                "fs/write_text_file",
                serde_json::json!({ "absolutePath": absolute_path, "content": content }),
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
            let absolute = absolute_host_path(&ctx.cwd, path);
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
            let absolute = absolute_host_path(&ctx.cwd, path);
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

fn absolute_host_path(cwd: &str, path: &str) -> String {
    let base = std::path::Path::new(cwd);
    let joined = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        base.join(path)
    };
    joined.to_string_lossy().replace('\\', "/")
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
                let path = params
                    .get("absolutePath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let content = files_writer
                    .lock()
                    .ok()
                    .and_then(|g| g.get(path).cloned())
                    .unwrap_or_default();
                serde_json::json!({ "content": content })
            } else if method == "fs/write_text_file" {
                let path = params
                    .get("absolutePath")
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
}
