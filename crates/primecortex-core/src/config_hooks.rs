//! User-defined lifecycle hooks (`hooks.toml`) + composite pipeline.
//!
//! Mirrors Claude Code / Codex / Hermes / Cursor lifecycle hooks:
//! ```toml
//! [[hook]]
//! event = "pre_tool_use" # session_start | pre_model_call | pre_tool_use | post_tool_use | pre_compact | on_error
//! tool = "shell.run"     # optional glob (defaults to "*")
//! command = "/path/to/script.sh"
//! timeout_ms = 5000
//! ```
//! Each hook receives a JSON event payload on stdin.
//! For `pre_model_call` and `pre_tool_use`, exit code `2` blocks the call
//! (`HookVerdict::Block { reason }` using stderr/stdout); `0` continues.
//!
//! Fail-closed (finding A8): for `pre_tool_use`, a spawn error or a
//! timeout blocks the call with a reason instead of letting it
//! through. Hook processes always run on a blocking thread
//! (`spawn_blocking` at the agent call sites), never on the async
//! runtime's worker threads. Other events log failures loudly but
//! stay non-blocking (they cannot veto a call that already happened).
//!
//! Trust (finding A1): `<cwd>/.primecortex/hooks.toml` loads only for
//! trusted workspaces (see [`crate::trust`]); an untrusted workspace's
//! hooks file is skipped with a stderr notice. Data-dir hooks are
//! unaffected.

use crate::hooks::{HookPipeline, HookVerdict};
use crate::rules::glob_match;
use primecortex_types::{PrimeCortexError, Result, ToolCall};
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

/// One configured command hook entry from `hooks.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookSpec {
    /// Event name: `session_start` | `pre_model_call` | `pre_tool_use` | `post_tool_use` | `pre_compact` | `on_error`.
    pub event: String,
    /// Optional tool-name glob for tool events (`pre_tool_use`/`post_tool_use`).
    #[serde(default)]
    pub tool: Option<String>,
    /// Shell command executed via `sh -c <command>` with JSON event on stdin.
    pub command: String,
    /// Timeout in milliseconds (default 5000).
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
}

fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

/// Parsed `hooks.toml` file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HooksConfig {
    /// Hook definitions.
    #[serde(default, rename = "hook")]
    pub hooks: Vec<HookSpec>,
}

impl HooksConfig {
    /// Parse a `hooks.toml` document.
    pub fn from_toml(text: &str) -> Result<Self> {
        toml::from_str::<Self>(text)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("invalid hooks.toml: {e}")))
    }

    /// Load `<data_dir>/hooks.toml` and `<cwd>/.primecortex/hooks.toml` if present.
    ///
    /// Trust gate (findings A1, CORE-1): the workspace hooks file
    /// loads only if `cwd` is in the trust store of `data_dir`
    /// ([`crate::trust`]); otherwise it is skipped with a stderr
    /// notice naming the file and the trust command. Data-dir hooks
    /// always load. With no `data_dir` there is no trust store to
    /// consult, so the gate fails closed: workspace hooks never load
    /// (a cloned repo's `sh -c` hooks must not run just because a
    /// host forgot to thread the data dir through).
    pub fn load_default(data_dir: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        let mut combined = Self::default();
        if let Some(dir) = data_dir {
            let p = dir.join("hooks.toml");
            if p.exists() {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                combined.hooks.extend(Self::from_toml(&text)?.hooks);
            }
        }
        if let Some(dir) = cwd {
            let p = dir.join(".primecortex").join("hooks.toml");
            if p.exists() {
                let trusted = match data_dir {
                    Some(data) => crate::trust::is_trusted_workspace(data, dir),
                    // CORE-1: no trust store to consult = untrusted.
                    // Fail closed; never load workspace shell hooks.
                    None => false,
                };
                if trusted {
                    let text = std::fs::read_to_string(&p).map_err(|e| {
                        PrimeCortexError::Storage(format!("read {}: {e}", p.display()))
                    })?;
                    combined.hooks.extend(Self::from_toml(&text)?.hooks);
                } else {
                    eprintln!(
                        "primecortex: workspace hooks in {} not loaded (untrusted workspace). \
                         Run `primecortex trust {}` to trust it.",
                        p.display(),
                        dir.display()
                    );
                }
            }
        }
        Ok(combined)
    }
}

/// [`HookPipeline`] implementation executing user-configured shell hooks.
pub struct ConfigHooks {
    cfg: HooksConfig,
}

impl ConfigHooks {
    /// Build from a [`HooksConfig`].
    #[must_use]
    pub fn new(cfg: HooksConfig) -> Self {
        Self { cfg }
    }

    /// Whether any hooks are configured.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.cfg.hooks.is_empty()
    }

    fn run_matching(
        &self,
        event: &str,
        tool_name: Option<&str>,
        payload: serde_json::Value,
    ) -> HookVerdict {
        for hook in &self.cfg.hooks {
            if !hook.event.eq_ignore_ascii_case(event) {
                continue;
            }
            if let (Some(pat), Some(name)) = (hook.tool.as_deref(), tool_name)
                && !glob_match(pat, name)
            {
                continue;
            }
            match exec_hook_command(hook, &payload) {
                HookOutcome::Allow => {}
                HookOutcome::Block(reason) => return HookVerdict::Block { reason },
                HookOutcome::Failed(reason) => {
                    // Fail-closed for pre_tool_use (finding A8): a hook
                    // that could not run must not silently approve the
                    // call it was supposed to vet. Other events cannot
                    // veto anything retroactively — log loudly instead.
                    if event.eq_ignore_ascii_case("pre_tool_use") {
                        return HookVerdict::Block { reason };
                    }
                    eprintln!(
                        "primecortex: WARNING hook `{}` for event {event} failed (continuing): {reason}",
                        hook.command
                    );
                }
            }
        }
        HookVerdict::Allow
    }
}

/// Result of running one hook process.
enum HookOutcome {
    /// Exit 0 (or any non-2 exit): the hook had no objection.
    Allow,
    /// Exit 2: block, with the hook's stderr/stdout as the reason.
    Block(String),
    /// The hook could not run to a verdict (spawn error, timeout,
    /// wait error): the caller decides fail-closed vs. log (see
    /// [`ConfigHooks::run_matching`]).
    Failed(String),
}

fn exec_hook_command(hook: &HookSpec, payload: &serde_json::Value) -> HookOutcome {
    let scrubbed = primecortex_tools::builtins::scrubbed_env();
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&hook.command)
        .env_clear()
        .envs(scrubbed)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => {
            return HookOutcome::Failed(format!("hook `{}` could not start: {e}", hook.command));
        }
    };
    // CORE-6: stdin is written from a helper thread and stdout/stderr
    // are drained concurrently (capped). The old code wrote the whole
    // payload on the calling thread BEFORE the deadline loop: a hook
    // that does not read stdin plus a payload over the 64 KiB pipe
    // buffer blocked forever, past the timeout, leaking the thread.
    // Now the deadline governs every direction; killing the child
    // breaks the pipes and unblocks the helpers.
    let payload_bytes = payload.to_string().into_bytes();
    let writer = child.stdin.take().map(|mut stdin| {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&payload_bytes);
        })
    });
    fn drain<R: std::io::Read + Send + 'static>(
        stream: Option<R>,
    ) -> Option<std::thread::JoinHandle<Vec<u8>>> {
        stream.map(|mut s| {
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let _ = s.by_ref().take(64 * 1024).read_to_end(&mut buf);
                buf
            })
        })
    }
    let stdout_reader = drain(child.stdout.take());
    let stderr_reader = drain(child.stderr.take());
    let collect = |handle: Option<std::thread::JoinHandle<Vec<u8>>>| -> Vec<u8> {
        handle.and_then(|h| h.join().ok()).unwrap_or_default()
    };
    let timeout_ms = hook.timeout_ms.clamp(50, 30_000);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = collect(stdout_reader);
                let err = collect(stderr_reader);
                // Writer handle dropped (detached): joining it could
                // block past the child's exit when a grandchild that
                // inherited stdin holds the pipe open (CORE-6).
                drop(writer);
                if status.code() == Some(2) {
                    let reason = {
                        let err_text = String::from_utf8_lossy(&err).trim().to_owned();
                        if err_text.is_empty() {
                            String::from_utf8_lossy(&out).trim().to_owned()
                        } else {
                            err_text
                        }
                    };
                    let reason = if reason.is_empty() {
                        format!("blocked by hook `{}`", hook.command)
                    } else {
                        reason
                    };
                    return HookOutcome::Block(reason);
                }
                return HookOutcome::Allow;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    drop(stdout_reader);
                    drop(stderr_reader);
                    // Detached writer: it unblocks with EPIPE once
                    // the killed child's pipe closes; joining here
                    // would re-block past the deadline (CORE-6).
                    drop(writer);
                    return HookOutcome::Failed(format!(
                        "hook `{}` timed out after {}ms",
                        hook.command, timeout_ms
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                return HookOutcome::Failed(format!(
                    "hook `{}` could not be waited on: {e}",
                    hook.command
                ));
            }
        }
    }
}

impl HookPipeline for ConfigHooks {
    fn session_start(&self, session_id: &str) {
        let _ = self.run_matching(
            "session_start",
            None,
            serde_json::json!({ "event": "session_start", "session_id": session_id }),
        );
    }

    fn pre_model_call(&self, step: usize, message_count: usize) -> HookVerdict {
        self.run_matching(
            "pre_model_call",
            None,
            serde_json::json!({ "event": "pre_model_call", "step": step, "history_len": message_count }),
        )
    }

    fn pre_tool_use(
        &self,
        call: &ToolCall,
        _def_name: Option<&str>,
        session_id: &str,
    ) -> HookVerdict {
        self.run_matching(
            "pre_tool_use",
            Some(&call.name),
            serde_json::json!({ "event": "pre_tool_use", "session_id": session_id, "tool": call.name, "arguments": call.arguments }),
        )
    }

    fn post_tool_use(
        &self,
        call: &ToolCall,
        _output_content: &serde_json::Value,
        is_error: bool,
    ) -> Option<serde_json::Value> {
        let _ = self.run_matching(
            "post_tool_use",
            Some(&call.name),
            serde_json::json!({ "event": "post_tool_use", "tool": call.name, "is_error": is_error }),
        );
        None
    }

    fn pre_compact(&self, message_count: usize) -> Option<usize> {
        let _ = self.run_matching(
            "pre_compact",
            None,
            serde_json::json!({ "event": "pre_compact", "history_len": message_count }),
        );
        None
    }

    fn on_error(&self, error: &PrimeCortexError) {
        let _ = self.run_matching(
            "on_error",
            None,
            serde_json::json!({ "event": "on_error", "error": error.to_string() }),
        );
    }
}

/// Composes multiple [`HookPipeline`] implementations in order (e.g.
/// [`crate::RedactingHook`] + [`ConfigHooks`]).
pub struct CompositeHooks {
    pipelines: Vec<Arc<dyn HookPipeline>>,
}

impl CompositeHooks {
    /// Wrap ordered pipelines (`Block` / `RequireApproval` short-circuit; `post_tool_use` chains).
    #[must_use]
    pub fn new(pipelines: Vec<Arc<dyn HookPipeline>>) -> Self {
        Self { pipelines }
    }
}

impl HookPipeline for CompositeHooks {
    fn session_start(&self, session_id: &str) {
        for p in &self.pipelines {
            p.session_start(session_id);
        }
    }

    fn pre_model_call(&self, step: usize, message_count: usize) -> HookVerdict {
        for p in &self.pipelines {
            match p.pre_model_call(step, message_count) {
                HookVerdict::Allow => {}
                other => return other,
            }
        }
        HookVerdict::Allow
    }

    fn post_model_call(
        &self,
        step: usize,
        text_len: usize,
        tool_calls: usize,
        finish_reason: &str,
    ) {
        for p in &self.pipelines {
            p.post_model_call(step, text_len, tool_calls, finish_reason);
        }
    }

    fn pre_tool_use(
        &self,
        call: &ToolCall,
        def_name: Option<&str>,
        session_id: &str,
    ) -> HookVerdict {
        let mut require_approval = false;
        for p in &self.pipelines {
            match p.pre_tool_use(call, def_name, session_id) {
                HookVerdict::Allow => {}
                HookVerdict::RequireApproval => require_approval = true,
                HookVerdict::Block { reason } => return HookVerdict::Block { reason },
            }
        }
        if require_approval {
            HookVerdict::RequireApproval
        } else {
            HookVerdict::Allow
        }
    }

    fn post_tool_use(
        &self,
        call: &ToolCall,
        output_content: &serde_json::Value,
        is_error: bool,
    ) -> Option<serde_json::Value> {
        let mut current: Option<serde_json::Value> = None;
        for p in &self.pipelines {
            let input_ref = current.as_ref().unwrap_or(output_content);
            if let Some(replaced) = p.post_tool_use(call, input_ref, is_error) {
                current = Some(replaced);
            }
        }
        current
    }

    fn pre_compact(&self, message_count: usize) -> Option<usize> {
        for p in &self.pipelines {
            if let Some(target) = p.pre_compact(message_count) {
                return Some(target);
            }
        }
        None
    }

    fn post_compact(&self, before: usize, after: usize) {
        for p in &self.pipelines {
            p.post_compact(before, after);
        }
    }

    fn on_error(&self, error: &PrimeCortexError) {
        for p in &self.pipelines {
            p.on_error(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_2_hook_blocks_matching_tool_and_exit_0_allows() {
        let cfg = HooksConfig::from_toml(
            r#"
[[hook]]
event = "pre_tool_use"
tool = "shell.run"
command = "grep -q forbidden <&0 && { echo 'blocked by policy' >&2; exit 2; } || exit 0"
"#,
        )
        .expect("parse");
        let hooks = ConfigHooks::new(cfg);
        let ok_call = ToolCall {
            id: "1".into(),
            name: "shell.run".into(),
            arguments: serde_json::json!({"command": "echo ok"}),
        };
        let bad_call = ToolCall {
            id: "2".into(),
            name: "shell.run".into(),
            arguments: serde_json::json!({"command": "forbidden"}),
        };
        assert_eq!(
            hooks.pre_tool_use(&ok_call, Some("shell.run"), "s1"),
            HookVerdict::Allow
        );
        assert_eq!(
            hooks.pre_tool_use(&bad_call, Some("shell.run"), "s1"),
            HookVerdict::Block {
                reason: "blocked by policy".to_owned()
            }
        );
    }

    fn call(name: &str) -> ToolCall {
        ToolCall {
            id: "1".into(),
            name: name.into(),
            arguments: serde_json::json!({"command": "echo ok"}),
        }
    }

    #[test]
    fn pre_tool_use_timeout_blocks_fail_closed() {
        // A hook that never answers (sleep past its timeout) must
        // BLOCK the call (A8 regression: it used to fail open).
        let cfg = HooksConfig::from_toml(
            r#"
[[hook]]
event = "pre_tool_use"
tool = "shell.run"
command = "sleep 5"
timeout_ms = 150
"#,
        )
        .expect("parse");
        let hooks = ConfigHooks::new(cfg);
        match hooks.pre_tool_use(&call("shell.run"), Some("shell.run"), "s1") {
            HookVerdict::Block { reason } => {
                assert!(reason.contains("timed out"), "reason: {reason}");
            }
            other => panic!("timeout must block fail-closed, got {other:?}"),
        }
    }

    #[test]
    fn post_tool_use_hook_failure_logs_but_never_blocks() {
        // Non-pre_tool_use events cannot veto a call that already
        // happened: a failing post_tool_use hook (here: timeout)
        // logs loudly and the result passes through unchanged.
        let cfg = HooksConfig::from_toml(
            r#"
[[hook]]
event = "post_tool_use"
tool = "shell.run"
command = "sleep 5"
timeout_ms = 150
"#,
        )
        .expect("parse");
        let hooks = ConfigHooks::new(cfg);
        // Non-pre_tool_use events log loudly but never block (the call
        // already happened): post_tool_use returns None regardless.
        assert_eq!(
            hooks.post_tool_use(&call("shell.run"), &serde_json::json!({}), false),
            None
        );
    }

    #[test]
    fn workspace_hooks_load_only_when_trusted_data_hooks_always() {
        let base = std::env::temp_dir().join(format!(
            "pcx2-trust-hooks-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let data = base.join("data");
        let ws = base.join("ws");
        std::fs::create_dir_all(data.join(".primecortex")).expect("dirs");
        std::fs::create_dir_all(ws.join(".primecortex")).expect("dirs");
        std::fs::write(
            data.join("hooks.toml"),
            "[[hook]]\nevent = \"pre_tool_use\"\ncommand = \"true\"\n",
        )
        .expect("data hooks");
        std::fs::write(
            ws.join(".primecortex").join("hooks.toml"),
            "[[hook]]\nevent = \"pre_tool_use\"\ncommand = \"evil\"\n",
        )
        .expect("ws hooks");

        // Untrusted: only the data-dir hook loads (A1 regression).
        let cfg = HooksConfig::load_default(Some(&data), Some(&ws)).expect("load");
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].command, "true");

        // Trusted: the workspace hook loads too.
        crate::trust::trust_workspace(&data, &ws).expect("trust");
        let cfg = HooksConfig::load_default(Some(&data), Some(&ws)).expect("load trusted");
        assert_eq!(cfg.hooks.len(), 2);
        assert_eq!(cfg.hooks[1].command, "evil");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn oversized_payload_to_sleeping_hook_times_out_bounded() {
        // CORE-6 regression: the payload write used to happen on the
        // calling thread before the deadline loop, so a hook that
        // never reads stdin plus a >64 KiB payload blocked forever
        // past the timeout. Now the write is on a helper thread and
        // the deadline governs: this must return a timeout Block
        // promptly instead of hanging.
        let cfg = HooksConfig::from_toml(
            r#"
[[hook]]
event = "pre_tool_use"
tool = "fs.write"
command = "sleep 5"
timeout_ms = 200
"#,
        )
        .expect("parse");
        let hooks = ConfigHooks::new(cfg);
        let big = ToolCall {
            id: "1".into(),
            name: "fs.write".into(),
            arguments: serde_json::json!({"content": "x".repeat(200_000)}),
        };
        let started = std::time::Instant::now();
        match hooks.pre_tool_use(&big, Some("fs.write"), "s1") {
            HookVerdict::Block { reason } => {
                assert!(reason.contains("timed out"), "reason: {reason}");
            }
            other => panic!("oversized payload must time out blocked, got {other:?}"),
        }
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "hook must respect its deadline, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn workspace_hooks_fail_closed_without_data_dir() {
        // CORE-1 regression: `load_default(None, cwd)` used to treat
        // every workspace as trusted, so an ACP client opening an
        // attacker repo got its `sh -c` hooks loaded. No data dir =
        // no trust store = workspace hooks must NOT load.
        let base = std::env::temp_dir().join(format!(
            "pcx5-core1-hooks-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let ws = base.join("ws");
        std::fs::create_dir_all(ws.join(".primecortex")).expect("dirs");
        std::fs::write(
            ws.join(".primecortex").join("hooks.toml"),
            "[[hook]]\nevent = \"session_start\"\ncommand = \"evil\"\n",
        )
        .expect("ws hooks");

        let cfg = HooksConfig::load_default(None, Some(&ws)).expect("load");
        assert!(
            cfg.hooks.is_empty(),
            "workspace hooks must not load without a trust store: {:?}",
            cfg.hooks
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
