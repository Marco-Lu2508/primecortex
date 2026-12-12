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

use crate::hooks::{HookPipeline, HookVerdict};
use crate::rules::glob_match;
use primecortex_types::{PrimeCortexError, Result, ToolCall};
use serde::{Deserialize, Serialize};
use std::io::Write as _;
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
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                combined.hooks.extend(Self::from_toml(&text)?.hooks);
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
            if let Some(reason) = exec_hook_command(hook, &payload) {
                return HookVerdict::Block { reason };
            }
        }
        HookVerdict::Allow
    }
}

fn exec_hook_command(hook: &HookSpec, payload: &serde_json::Value) -> Option<String> {
    let scrubbed = primecortex_tools::builtins::scrubbed_env();
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&hook.command)
        .env_clear()
        .envs(scrubbed)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let Ok(mut child) = cmd.spawn() else {
        return None;
    };
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let deadline = Instant::now() + Duration::from_millis(hook.timeout_ms.clamp(50, 30_000));
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if status.code() == Some(2) {
                    let out = child.wait_with_output().ok();
                    let reason = out
                        .as_ref()
                        .map(|o| {
                            let err = String::from_utf8_lossy(&o.stderr).trim().to_owned();
                            if err.is_empty() {
                                String::from_utf8_lossy(&o.stdout).trim().to_owned()
                            } else {
                                err
                            }
                        })
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| format!("blocked by hook `{}`", hook.command));
                    return Some(reason);
                }
                return None;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return None,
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
}
