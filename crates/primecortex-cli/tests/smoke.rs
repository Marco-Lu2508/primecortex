//! Public-API smoke test: the workspace crates link and construct cleanly.

use primecortex_core::{Agent, AgentConfig};
use primecortex_provider::fake::FakeProvider;
use primecortex_tools::{ToolContext, ToolRegistry, builtins::ReadFileTool};
use primecortex_types::{MemoryEntry, MemoryKind, Message, Skill};
use std::sync::Arc;

#[tokio::test]
async fn agent_turn_with_fake_provider() {
    let mut reg = ToolRegistry::new();
    reg.register(Arc::new(ReadFileTool));
    let agent = Agent::new(
        Arc::new(FakeProvider::text_only("smoke ok")),
        Arc::new(reg),
        AgentConfig::default(),
    );
    let ctx = ToolContext {
        cwd: "/tmp".into(),
        session_id: "smoke".into(),
    };
    let mut history: Vec<Message> = Vec::new();
    let out = agent
        .run_turn(&mut history, "ping", &ctx)
        .await
        .expect("turn");
    assert_eq!(out.text, "smoke ok");
}

#[test]
fn memory_and_skill_types_construct() {
    let e = MemoryEntry::new(MemoryKind::Fact, "smoke fact");
    assert_eq!(e.kind, MemoryKind::Fact);
    let s = Skill::candidate("smoke", "smoke skill", "do smoke");
    assert!(!s.is_usable());
}
