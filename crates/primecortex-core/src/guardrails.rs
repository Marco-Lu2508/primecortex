//! Loop guardrails: step budgets, repeat-detection, approval policy.

use primecortex_types::ToolDefinition;

/// What the guardrails decide for one proposed tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardrailDecision {
    /// Run it.
    Allow,
    /// Ask a human first (tool is marked `requires_approval`).
    NeedsApproval,
    /// Refuse outright (budget exhausted).
    Deny,
}

/// Loop safety policy.
#[derive(Debug, Clone)]
pub struct Guardrails {
    /// Max model/tool rounds per user turn.
    pub max_steps: usize,
    /// Max identical consecutive tool calls before denying.
    pub max_repeats: usize,
}

impl Default for Guardrails {
    fn default() -> Self {
        Self {
            max_steps: 25,
            max_repeats: 3,
        }
    }
}

impl Guardrails {
    /// Decide whether `def` may run at `step` (0-based) after `repeats`
    /// identical consecutive calls.
    #[must_use]
    pub fn decide(&self, def: &ToolDefinition, step: usize, repeats: usize) -> GuardrailDecision {
        if step >= self.max_steps || repeats >= self.max_repeats {
            return GuardrailDecision::Deny;
        }
        if def.requires_approval {
            return GuardrailDecision::NeedsApproval;
        }
        GuardrailDecision::Allow
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(approval: bool) -> ToolDefinition {
        ToolDefinition {
            name: "t".into(),
            description: "d".into(),
            parameters: serde_json::json!({}),
            requires_approval: approval,
            mutates: false,
        }
    }

    #[test]
    fn approval_tools_need_human() {
        let g = Guardrails::default();
        assert_eq!(g.decide(&def(true), 0, 0), GuardrailDecision::NeedsApproval);
        assert_eq!(g.decide(&def(false), 0, 0), GuardrailDecision::Allow);
        assert_eq!(g.decide(&def(false), 25, 0), GuardrailDecision::Deny);
    }
}
