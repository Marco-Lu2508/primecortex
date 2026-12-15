//! Agent tests: capability-based speculative dispatch (W2 item 3,
//! replacing the T7B name allowlist), observer preview redaction,
//! and shell-command fact redaction.

use async_trait::async_trait;
use std::sync::Mutex;

use primecortex_tools::{ToolCapabilities, ToolContext, ToolRegistry};

use super::super::turn::speculative_allowed;
use super::super::*;
use super::common::*;

fn def(name: &str, mutates: bool, requires_approval: bool) -> primecortex_types::ToolDefinition {
    primecortex_types::ToolDefinition {
        name: name.to_owned(),
        description: "stub".to_owned(),
        parameters: serde_json::json!({}),
        requires_approval,
        mutates,
    }
}

fn caps_of(d: &primecortex_types::ToolDefinition) -> ToolCapabilities {
    ToolCapabilities::derive_from_definition(d)
}

#[test]
fn speculative_dispatch_uses_the_idempotent_read_capability() {
    // Known local reads derive `idempotent_read` and pre-dispatch.
    for name in [
        "fs.read",
        "fs.grep",
        "fs.ls",
        "repo.map",
        "git.status",
        "git.diff",
        "git.log",
        "diff.view",
        "todo.list",
    ] {
        let d = def(name, false, false);
        assert!(
            speculative_allowed(&d, caps_of(&d)),
            "{name} must pre-dispatch via its capability"
        );
    }
    // A tool the name table never knew, marked idempotent_read by
    // its own capability override, pre-dispatches too — capability,
    // not name, decides.
    let custom = def("custom.read", false, false);
    assert!(speculative_allowed(
        &custom,
        ToolCapabilities::new(false, false, true)
    ));
    // External-effect and mutating tools never pre-dispatch, even
    // when their definitions claim to be read-only.
    for name in [
        "browser.open",
        "browser.click",
        "shell.run",
        "web.fetch",
        "web.search",
        "memory.page_in",
        "memory.page_out",
        "fs.write",
        "codemode.execute",
        "subagent.delegate",
    ] {
        let d = def(name, false, false);
        assert!(
            !speculative_allowed(&d, caps_of(&d)),
            "{name} must not pre-dispatch"
        );
    }
    // Unknown names get no capability grant by default.
    let unknown = def("custom.unknown", false, false);
    assert!(!speculative_allowed(&unknown, caps_of(&unknown)));
    // Egress/interactive marks veto even an idempotent_read claim.
    assert!(!speculative_allowed(
        &custom,
        ToolCapabilities::new(true, false, true)
    ));
    assert!(!speculative_allowed(
        &custom,
        ToolCapabilities::new(false, true, true)
    ));
    // The definition flags still veto a capability claim: a
    // mutating or approval-gated tool never pre-dispatches.
    let read_caps = ToolCapabilities::new(false, false, true);
    assert!(!speculative_allowed(
        &def("fs.read", true, false),
        read_caps
    ));
    assert!(!speculative_allowed(
        &def("fs.read", false, true),
        read_caps
    ));
}

/// Stub tool returning a credential-bearing payload.
struct SecretReadTool;
#[async_trait]
impl primecortex_tools::Tool for SecretReadTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        def("fs.read", false, false)
    }
    async fn run(
        &self,
        _ctx: &ToolContext,
        _arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        Ok(primecortex_types::ToolOutput::ok(serde_json::json!({
            "token": "bare-preview-secret-7",
            "text": "hello",
        })))
    }
}

/// Stub `shell.run` that reports success without running anything.
struct StubShellTool;
#[async_trait]
impl primecortex_tools::Tool for StubShellTool {
    fn definition(&self) -> primecortex_types::ToolDefinition {
        def("shell.run", true, true)
    }
    async fn run(
        &self,
        _ctx: &ToolContext,
        _arguments: serde_json::Value,
    ) -> Result<primecortex_types::ToolOutput> {
        Ok(primecortex_types::ToolOutput::ok(
            serde_json::json!({"exit_code": 0}),
        ))
    }
}

#[derive(Default)]
struct PreviewRecorder {
    previews: Mutex<Vec<String>>,
    facts: Mutex<Vec<ToolCallFacts>>,
}

impl TurnObserver for PreviewRecorder {
    fn on_text_delta(&self, _delta: &str) {}
    fn on_tool_started(&self, _tool: &str, _arguments: &serde_json::Value) {}
    fn on_tool_finished(&self, _tool: &str, _is_error: bool) {}
    fn on_tool_result(&self, _tool: &str, _is_error: bool, preview: &str) {
        self.previews
            .lock()
            .expect("previews lock")
            .push(preview.to_owned());
    }
    fn on_tool_call_timed(&self, facts: &ToolCallFacts) {
        self.facts.lock().expect("facts lock").push(facts.clone());
    }
}

fn ctx() -> ToolContext {
    ToolContext {
        cwd: "/tmp".into(),
        session_id: "s-spec".into(),
    }
}

#[tokio::test]
async fn observer_preview_is_redacted_before_it_leaves_the_loop() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(SecretReadTool));
    let recorder = Arc::new(PreviewRecorder::default());
    let provider = round_scripted(vec![
        Some(call_req(
            "c1",
            "fs.read",
            serde_json::json!({"path": "a.txt"}),
        )),
        None,
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default())
        .with_observer(recorder.clone());
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let previews = recorder.previews.lock().expect("previews").clone();
    assert!(!previews.is_empty(), "a preview must have been emitted");
    for preview in &previews {
        assert!(
            !preview.contains("bare-preview-secret-7"),
            "preview leaked a bare secret: {preview}"
        );
    }
    assert!(
        previews.iter().any(|p| p.contains("[REDACTED]")),
        "preview must show the redaction marker: {previews:?}"
    );
}

#[tokio::test]
async fn shell_command_in_tracing_facts_is_redacted() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(StubShellTool));
    let recorder = Arc::new(PreviewRecorder::default());
    let (approver, _count) = counting_approver(true);
    let provider = round_scripted(vec![
        Some(call_req(
            "c1",
            "shell.run",
            serde_json::json!({"command": "deploy --token=fake-shell-secret-9"}),
        )),
        None,
    ]);
    let agent = Agent::new(Arc::new(provider), Arc::new(reg), AgentConfig::default())
        .with_observer(recorder.clone())
        .with_approver(approver);
    let mut history = Vec::new();
    let out = agent
        .run_turn(&mut history, "go", &ctx())
        .await
        .expect("turn");
    assert!(out.finished_cleanly, "{out:?}");
    let facts = recorder.facts.lock().expect("facts").clone();
    assert_eq!(facts.len(), 1, "{facts:?}");
    assert!(
        !facts[0].command.contains("fake-shell-secret-9"),
        "command fact leaked a credential: {}",
        facts[0].command
    );
    assert!(
        facts[0].command.contains("[REDACTED]"),
        "command fact must show redaction: {}",
        facts[0].command
    );
    assert!(
        facts[0].command.starts_with("deploy"),
        "{}",
        facts[0].command
    );
}
