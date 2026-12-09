//! The agent loop: stream -> tools -> feed back -> repeat.

use crate::{GuardrailDecision, Guardrails};
use futures::StreamExt;
use primecortex_provider::{CompletionRequest, Provider, ProviderEvent};
use primecortex_tools::{ToolContext, ToolRegistry};
use primecortex_types::{ContentPart, Message, PrimeCortexError, Result, Role, ToolCall};
use std::sync::Arc;

/// Runtime knobs for one agent instance.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    /// System prompt prefix.
    pub system: String,
    /// Reasoning effort sent to the provider (`max` by default).
    pub reasoning_effort: String,
    /// Guardrail policy.
    pub guardrails: Guardrails,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            system: "You are PrimeCortex, a fast Rust agent that learns. Use tools when they help; verify with real output.".to_owned(),
            reasoning_effort: "max".to_owned(),
            guardrails: Guardrails::default(),
        }
    }
}

/// Human approval callback: returns true to allow a gated tool call.
pub type Approver = Arc<dyn Fn(&str, &serde_json::Value) -> bool + Send + Sync>;

/// Result of one user turn.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Full assistant text produced this turn.
    pub text: String,
    /// Tool calls executed this turn (names, in order).
    pub tools_run: Vec<String>,
    /// Model/tool rounds consumed.
    pub steps: usize,
    /// Whether the turn ended because the model stopped cleanly.
    pub finished_cleanly: bool,
}

/// The PrimeCortex agent loop.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    approver: Option<Approver>,
    cfg: AgentConfig,
}

impl Agent {
    /// Build an agent from provider + registry (approver optional).
    #[must_use]
    pub fn new(provider: Arc<dyn Provider>, tools: Arc<ToolRegistry>, cfg: AgentConfig) -> Self {
        Self {
            provider,
            tools,
            approver: None,
            cfg,
        }
    }

    /// Attach a human-approval callback for gated tools.
    #[must_use]
    pub fn with_approver(mut self, approver: Approver) -> Self {
        self.approver = Some(approver);
        self
    }

    /// Run one user turn against `history` (mutated in place with the new
    /// user message, assistant replies and tool results).
    pub async fn run_turn(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
    ) -> Result<TurnOutcome> {
        history.push(Message::user(user_text));
        let mut all_text = String::new();
        let mut tools_run: Vec<String> = Vec::new();
        let mut last_call_sig: Option<(String, String)> = None;
        let mut repeats = 0usize;

        for step in 0..self.cfg.guardrails.max_steps {
            let req = CompletionRequest {
                system: self.cfg.system.clone(),
                messages: history.clone(),
                tools: self.tools.definitions(),
                reasoning_effort: self.cfg.reasoning_effort.clone(),
                max_tokens: None,
            };
            let mut stream = self.provider.stream(req).await?;
            let mut turn_text = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finish_reason = String::new();
            while let Some(event) = stream.next().await {
                match event? {
                    ProviderEvent::TextDelta(t) => turn_text.push_str(&t),
                    ProviderEvent::ThinkingDelta(_) => {}
                    ProviderEvent::ToolCall(c) => {
                        calls.push(ToolCall {
                            id: c.id,
                            name: c.name,
                            arguments: c.arguments,
                        });
                    }
                    ProviderEvent::Done {
                        finish_reason: fr, ..
                    } => finish_reason = fr,
                }
            }

            let mut assistant_parts: Vec<ContentPart> = Vec::new();
            if !turn_text.is_empty() {
                assistant_parts.push(ContentPart::Text {
                    text: turn_text.clone(),
                });
            }
            for c in &calls {
                assistant_parts.push(ContentPart::ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                });
            }
            if !assistant_parts.is_empty() {
                history.push(Message {
                    role: Role::Assistant,
                    content: assistant_parts,
                });
            }
            all_text.push_str(&turn_text);

            if calls.is_empty() {
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step + 1,
                    finished_cleanly: finish_reason == "stop" || finish_reason.is_empty(),
                });
            }

            let defs = self.tools.definitions();
            for call in &calls {
                let sig = (call.name.clone(), call.arguments.to_string());
                if last_call_sig.as_ref() == Some(&sig) {
                    repeats += 1;
                } else {
                    repeats = 0;
                    last_call_sig = Some(sig);
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let decision = match &def {
                    Some(d) => self.cfg.guardrails.decide(d, step, repeats),
                    None => GuardrailDecision::Deny,
                };
                let output = match decision {
                    GuardrailDecision::Allow => match self.tools.dispatch(ctx, call).await {
                        Ok(o) => o,
                        Err(PrimeCortexError::NotFound(m)) => {
                            primecortex_types::ToolOutput::error(m)
                        }
                        Err(e) => primecortex_types::ToolOutput::error(e.to_string()),
                    },
                    GuardrailDecision::NeedsApproval => {
                        let approved = self
                            .approver
                            .as_ref()
                            .map(|a| a(&call.name, &call.arguments))
                            .unwrap_or(false);
                        if approved {
                            self.tools.dispatch(ctx, call).await.unwrap_or_else(|e| {
                                primecortex_types::ToolOutput::error(e.to_string())
                            })
                        } else {
                            primecortex_types::ToolOutput::error(format!(
                                "tool {} was not approved by the user",
                                call.name
                            ))
                        }
                    }
                    GuardrailDecision::Deny => primecortex_types::ToolOutput::error(format!(
                        "tool {} denied by guardrails (step budget or repeat limit)",
                        call.name
                    )),
                };
                tools_run.push(call.name.clone());
                history.push(Message {
                    role: Role::Tool,
                    content: vec![ContentPart::ToolResult {
                        tool_call_id: call.id.clone(),
                        name: call.name.clone(),
                        content: output.content,
                        is_error: output.is_error,
                    }],
                });
            }
        }

        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps: self.cfg.guardrails.max_steps,
            finished_cleanly: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use primecortex_provider::fake::FakeProvider;
    use primecortex_tools::builtins::ReadFileTool;

    fn registry() -> Arc<ToolRegistry> {
        let mut r = ToolRegistry::new();
        r.register(Arc::new(ReadFileTool));
        Arc::new(r)
    }

    #[tokio::test]
    async fn text_turn_completes() {
        let agent = Agent::new(
            Arc::new(FakeProvider::text_only("done")),
            registry(),
            AgentConfig::default(),
        );
        let ctx = ToolContext {
            cwd: "/tmp".into(),
            session_id: "s".into(),
        };
        let mut history = Vec::new();
        let out = agent
            .run_turn(&mut history, "hi", &ctx)
            .await
            .expect("turn");
        assert_eq!(out.text, "done");
        assert!(out.finished_cleanly);
        assert_eq!(history.len(), 2);
    }
}
