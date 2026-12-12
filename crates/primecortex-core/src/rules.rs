//! Granular tool policy & autonomy rules (Grok Bot Ask/Allow, Dots Custom Rules,
//! Muse per-tool permissions).
//!
//! Loaded from `<data-dir>/rules.toml` and `<cwd>/.primecortex/rules.toml`:
//! ```toml
//! [[rule]]
//! tool = "shell.run"
//! pattern = "cargo test*"
//! action = "allow" # allow | ask | deny
//! ```
//! Precedence across matching rules: `deny` > `ask` > `allow`. When no rule
//! matches, built-in guardrail defaults apply.

use crate::guardrails::GuardrailDecision;
use primecortex_types::{PrimeCortexError, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;

/// Policy decision configured by an operator or workspace rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    /// Automatically allow without prompting (still bounded by step/repeat/trifecta caps).
    Allow,
    /// Require explicit human approval.
    Ask,
    /// Refuse unconditionally.
    Deny,
}

impl RuleAction {
    /// Map to [`GuardrailDecision`].
    #[must_use]
    pub const fn to_decision(self) -> GuardrailDecision {
        match self {
            Self::Allow => GuardrailDecision::Allow,
            Self::Ask => GuardrailDecision::NeedsApproval,
            Self::Deny => GuardrailDecision::Deny,
        }
    }
}

/// One declarative rule matching tool name and optional argument pattern.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRule {
    /// Tool name glob (e.g. `"shell.run"`, `"fs.*"`, `"*"`).
    pub tool: String,
    /// Optional glob matched against extracted command/path/url or canonical args JSON.
    #[serde(default)]
    pub pattern: Option<String>,
    /// Decision when matched.
    pub action: RuleAction,
}

/// Collection of policy rules loaded from TOML files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRuleSet {
    /// Ordered rule entries (`rule` in TOML).
    #[serde(default, rename = "rule")]
    pub rules: Vec<PolicyRule>,
}

impl PolicyRuleSet {
    /// Parse a `rules.toml` document.
    pub fn from_toml(text: &str) -> Result<Self> {
        toml::from_str::<Self>(text)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("invalid rules.toml: {e}")))
    }

    /// Load rules from `<data_dir>/rules.toml` and `<cwd>/.primecortex/rules.toml`
    /// if present (missing files are ignored cleanly; invalid TOML errors).
    pub fn load_default(data_dir: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        let mut combined = Self::default();
        if let Some(dir) = data_dir {
            let p = dir.join("rules.toml");
            if p.exists() {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                combined.rules.extend(Self::from_toml(&text)?.rules);
            }
        }
        if let Some(dir) = cwd {
            let p = dir.join(".primecortex").join("rules.toml");
            if p.exists() {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                combined.rules.extend(Self::from_toml(&text)?.rules);
            }
        }
        Ok(combined)
    }

    /// Evaluate all matching rules for `(tool_name, arguments)`.
    /// Strict safety precedence: `Deny` > `Ask` > `Allow`.
    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: &str,
        arguments: Option<&serde_json::Value>,
    ) -> Option<GuardrailDecision> {
        if self.rules.is_empty() {
            return None;
        }
        let target_text = extract_match_target(arguments);
        let mut has_ask = false;
        let mut has_allow = false;
        for rule in &self.rules {
            if !glob_match(&rule.tool, tool_name) {
                continue;
            }
            if let Some(pat) = rule
                .pattern
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !target_text.iter().any(|cand| glob_match(pat, cand))
            {
                continue;
            }
            match rule.action {
                RuleAction::Deny => return Some(GuardrailDecision::Deny),
                RuleAction::Ask => has_ask = true,
                RuleAction::Allow => has_allow = true,
            }
        }
        if has_ask {
            Some(GuardrailDecision::NeedsApproval)
        } else if has_allow {
            Some(GuardrailDecision::Allow)
        } else {
            None
        }
    }
}

fn extract_match_target(arguments: Option<&serde_json::Value>) -> Vec<String> {
    let mut out = Vec::new();
    let Some(val) = arguments else {
        return out;
    };
    if let Some(map) = val.as_object() {
        for key in ["command", "cmd", "path", "file", "url", "query"] {
            if let Some(serde_json::Value::String(s)) = map.get(key) {
                out.push(s.clone());
            }
        }
    }
    out.push(val.to_string());
    out
}

/// Simple `*` and `?` glob match (case-sensitive).
#[must_use]
pub fn glob_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None::<usize>, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deny_beats_ask_beats_allow_and_matches_globs() {
        let toml = r#"
[[rule]]
tool = "shell.run"
pattern = "cargo test*"
action = "allow"

[[rule]]
tool = "shell.run"
pattern = "*rm -rf*"
action = "deny"

[[rule]]
tool = "fs.*"
pattern = ".env*"
action = "ask"
"#;
        let set = PolicyRuleSet::from_toml(toml).expect("parse");
        assert_eq!(
            set.evaluate(
                "shell.run",
                Some(&serde_json::json!({"command": "cargo test -p foo"}))
            ),
            Some(GuardrailDecision::Allow)
        );
        assert_eq!(
            set.evaluate(
                "shell.run",
                Some(&serde_json::json!({"command": "cargo test && rm -rf /"}))
            ),
            Some(GuardrailDecision::Deny)
        );
        assert_eq!(
            set.evaluate("fs.write", Some(&serde_json::json!({"path": ".env.prod"}))),
            Some(GuardrailDecision::NeedsApproval)
        );
        assert_eq!(
            set.evaluate("fs.read", Some(&serde_json::json!({"path": "src/main.rs"}))),
            None
        );
    }
}
