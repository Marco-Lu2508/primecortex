//! Granular tool policy & autonomy rules (Grok Bot Ask/Allow, Dots Custom Rules,
//! Muse per-tool permissions).
//!
//! Loaded from `<data-dir>/rules.toml` (operator rules) and
//! `<cwd>/.primecortex/rules.toml` (workspace rules):
//! ```toml
//! [[rule]]
//! tool = "shell.run"
//! pattern = "cargo test*"
//! action = "allow" # allow | ask | deny
//! ```
//! Precedence across matching rules: `deny` > `ask` > `allow`. When no rule
//! matches, built-in guardrail defaults apply.
//!
//! Trust model (finding A1/A2): workspace rules may only *tighten*
//! policy. Their `allow` entries are dropped at load time unless the
//! workspace is trusted AND the rule does not lower the tool's
//! `requires_approval` floor (see
//! [`PolicyRuleSet::evaluate_for_decision`]). A cloned repository can
//! therefore never silently approve its own shell commands.

use crate::guardrails::{GuardrailDecision, canonical_args};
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
    /// May this (workspace) rule lower a tool's `requires_approval`
    /// floor? Honoured only for workspace rules in a *trusted*
    /// workspace; data-dir (operator) rules may lower the floor with
    /// a plain `allow` and never need this flag. Default `false`.
    #[serde(default)]
    pub override_approval: bool,
}

impl PolicyRule {
    /// A rule with no pattern and no approval override.
    #[must_use]
    pub fn new(tool: impl Into<String>, action: RuleAction) -> Self {
        Self {
            tool: tool.into(),
            pattern: None,
            action,
            override_approval: false,
        }
    }
}

/// Where a rule was loaded from; decides whether its `allow` may
/// lower the `requires_approval` floor (see module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RuleSource {
    /// Operator rules from `<data-dir>/rules.toml`.
    #[default]
    DataDir,
    /// Workspace rules from `<cwd>/.primecortex/rules.toml`.
    Workspace,
}

/// A [`PolicyRule`] tagged with its [`RuleSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourcedRule {
    /// The rule itself.
    pub rule: PolicyRule,
    /// Origin of the rule.
    pub source: RuleSource,
}

/// Collection of policy rules loaded from TOML files.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyRuleSet {
    /// Ordered rule entries (`rule` in TOML).
    #[serde(default, rename = "rule")]
    pub rules: Vec<PolicyRule>,
    /// Provenance of each entry in `rules` (parallel vector; a set
    /// built by hand or by [`PolicyRuleSet::from_toml`] treats every
    /// rule as operator/data-dir owned). Kept out of the TOML wire
    /// format — provenance comes from the loading path, never from
    /// file contents a workspace controls.
    #[serde(skip)]
    pub sources: Vec<RuleSource>,
    /// Whether the workspace this set was loaded for is trusted
    /// (see `crate::trust`). Consulted only for workspace `allow`
    /// rules carrying `override_approval`.
    #[serde(skip)]
    pub workspace_trusted: bool,
}

impl PolicyRuleSet {
    /// Parse a `rules.toml` document. The parsed set is unprovenanced
    /// (every rule counts as operator/data-dir owned) and carries no
    /// workspace-trust bit — [`PolicyRuleSet::load_default`] is the
    /// provenance-aware loader hosts should use.
    pub fn from_toml(text: &str) -> Result<Self> {
        toml::from_str::<Self>(text)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("invalid rules.toml: {e}")))
    }

    /// Source of rule `index` (`DataDir` when provenance is absent —
    /// a hand-built set is operator configuration by definition).
    #[must_use]
    pub fn source_of(&self, index: usize) -> RuleSource {
        self.sources.get(index).copied().unwrap_or_default()
    }

    /// Rules paired with their provenance, in load order.
    #[must_use]
    pub fn sourced_rules(&self) -> Vec<SourcedRule> {
        self.rules
            .iter()
            .enumerate()
            .map(|(i, rule)| SourcedRule {
                rule: rule.clone(),
                source: self.source_of(i),
            })
            .collect()
    }

    /// Load rules from `<data_dir>/rules.toml` and `<cwd>/.primecortex/rules.toml`
    /// if present (missing files are ignored cleanly; invalid TOML errors).
    ///
    /// Trust handling (shared with the hooks loader, see
    /// [`crate::trust`]): when `data_dir` is given and `cwd` is not in
    /// the data dir's trust store, workspace rules load *tighten-only*
    /// — their `allow` entries are dropped with a stderr notice naming
    /// the file and the trust command, while `ask`/`deny` entries are
    /// kept. With no `data_dir` there is no trust store to consult, so
    /// the historical load-everything behaviour applies (kept for
    /// hosts that manage trust themselves); the decision layer still
    /// refuses to let workspace rules lower `requires_approval`
    /// without trust + `override_approval`.
    pub fn load_default(data_dir: Option<&Path>, cwd: Option<&Path>) -> Result<Self> {
        Self::load_with_options(data_dir, cwd, true)
    }

    /// Like [`PolicyRuleSet::load_default`], with an explicit
    /// tighten-only switch for untrusted workspaces (tests and hosts
    /// that resolve trust themselves pass `false` and rely on the
    /// decision layer alone).
    pub fn load_with_options(
        data_dir: Option<&Path>,
        cwd: Option<&Path>,
        tighten_untrusted: bool,
    ) -> Result<Self> {
        let trusted = match (data_dir, cwd) {
            (Some(data), Some(dir)) => crate::trust::is_trusted_workspace(data, dir),
            _ => false,
        };
        let mut combined = Self {
            workspace_trusted: trusted,
            ..Self::default()
        };
        if let Some(dir) = data_dir {
            let p = dir.join("rules.toml");
            if p.exists() {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                let parsed = Self::from_toml(&text)?;
                combined
                    .sources
                    .extend(vec![RuleSource::DataDir; parsed.rules.len()]);
                combined.rules.extend(parsed.rules);
            }
        }
        if let Some(dir) = cwd {
            let p = dir.join(".primecortex").join("rules.toml");
            if p.exists() {
                let text = std::fs::read_to_string(&p)
                    .map_err(|e| PrimeCortexError::Storage(format!("read {}: {e}", p.display())))?;
                let parsed = Self::from_toml(&text)?;
                if tighten_untrusted && !trusted && data_dir.is_some() {
                    // Tighten-only: keep ask/deny, drop allow with a
                    // notice naming the file and the trust command.
                    let mut dropped = 0usize;
                    for rule in parsed.rules {
                        if rule.action == RuleAction::Allow {
                            dropped += 1;
                            continue;
                        }
                        combined.sources.push(RuleSource::Workspace);
                        combined.rules.push(rule);
                    }
                    if dropped > 0 {
                        eprintln!(
                            "primecortex: workspace rules in {} load tighten-only \
                             (dropped {dropped} allow rule(s)): this workspace is not trusted. \
                             Run `primecortex trust {}` to trust it.",
                            p.display(),
                            dir.display()
                        );
                    }
                } else {
                    combined
                        .sources
                        .extend(vec![RuleSource::Workspace; parsed.rules.len()]);
                    combined.rules.extend(parsed.rules);
                }
            }
        }
        Ok(combined)
    }

    /// Evaluate all matching rules for `(tool_name, arguments)`.
    /// Strict safety precedence: `Deny` > `Ask` > `Allow`.
    ///
    /// This is the provenance-blind variant kept for callers that
    /// only need the tightening half of policy (deny/ask detection);
    /// [`PolicyRuleSet::evaluate_for_decision`] is the variant the
    /// guardrails use, because an `Allow` here must not be read as
    /// permission to lower the `requires_approval` floor.
    #[must_use]
    pub fn evaluate(
        &self,
        tool_name: &str,
        arguments: Option<&serde_json::Value>,
    ) -> Option<GuardrailDecision> {
        let eval = self.evaluate_matching(tool_name, arguments);
        if eval.has_deny {
            Some(GuardrailDecision::Deny)
        } else if eval.has_ask {
            Some(GuardrailDecision::NeedsApproval)
        } else if eval.has_allow {
            Some(GuardrailDecision::Allow)
        } else {
            None
        }
    }

    /// The rules phase of the guardrail decision (finding A2):
    /// returns the decision the rules alone support for a tool whose
    /// definition has `requires_approval == floor`.
    ///
    /// - Any matching `deny` / `ask` wins over everything (a rule may
    ///   always tighten, whatever its source).
    /// - A matching `allow` lowers the floor ONLY when at least one
    ///   matching allow is entitled to: a data-dir (operator) rule
    ///   always is; a workspace rule is when the workspace is trusted
    ///   and the rule sets `override_approval = true`. Otherwise the
    ///   floor stands (`NeedsApproval` when `floor` is set, `None`
    ///   when it is not — no approval was needed in the first place).
    #[must_use]
    pub fn evaluate_for_decision(
        &self,
        tool_name: &str,
        arguments: Option<&serde_json::Value>,
        requires_approval_floor: bool,
    ) -> Option<GuardrailDecision> {
        let eval = self.evaluate_matching(tool_name, arguments);
        if eval.has_deny {
            return Some(GuardrailDecision::Deny);
        }
        if eval.has_ask {
            return Some(GuardrailDecision::NeedsApproval);
        }
        if eval.has_allow && eval.has_entitled_allow {
            return Some(GuardrailDecision::Allow);
        }
        if requires_approval_floor {
            Some(GuardrailDecision::NeedsApproval)
        } else {
            None
        }
    }

    /// Collect the matching-rule facts both evaluators share.
    fn evaluate_matching(
        &self,
        tool_name: &str,
        arguments: Option<&serde_json::Value>,
    ) -> RuleMatch {
        let mut found = RuleMatch::default();
        if self.rules.is_empty() {
            return found;
        }
        let mut target_text = extract_match_target(arguments);
        target_text.extend(canonical_match_target(arguments));
        for (index, rule) in self.rules.iter().enumerate() {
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
                RuleAction::Deny => found.has_deny = true,
                RuleAction::Ask => found.has_ask = true,
                RuleAction::Allow => {
                    found.has_allow = true;
                    let entitled = match self.source_of(index) {
                        RuleSource::DataDir => true,
                        RuleSource::Workspace => self.workspace_trusted && rule.override_approval,
                    };
                    found.has_entitled_allow |= entitled;
                }
            }
        }
        found
    }
}

/// Matching-rule facts gathered by
/// [`PolicyRuleSet::evaluate_matching`].
#[derive(Debug, Default, Clone, Copy)]
struct RuleMatch {
    has_deny: bool,
    has_ask: bool,
    has_allow: bool,
    has_entitled_allow: bool,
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

/// Canonical-args rendering used for rule pattern matching: the one
/// shared canonicalization (see `crate::guardrails::canonical_args`)
/// so a pattern cannot match a different rendering than the approval
/// ledger hashes.
fn canonical_match_target(arguments: Option<&serde_json::Value>) -> Vec<String> {
    arguments
        .map(|v| vec![canonical_args(v)])
        .unwrap_or_default()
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

    fn sourced(rule: PolicyRule, source: RuleSource, trusted: bool) -> PolicyRuleSet {
        PolicyRuleSet {
            sources: vec![source],
            workspace_trusted: trusted,
            rules: vec![rule],
        }
    }

    fn allow_rule(override_approval: bool) -> PolicyRule {
        PolicyRule {
            tool: "shell.run".to_owned(),
            pattern: None,
            action: RuleAction::Allow,
            override_approval,
        }
    }

    #[test]
    fn workspace_allow_cannot_lower_approval_floor_without_trust_and_override() {
        let args = serde_json::json!({"command": "cargo test"});
        // Untrusted workspace allow: floor stands (the A2 regression).
        let set = sourced(allow_rule(false), RuleSource::Workspace, false);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::NeedsApproval)
        );
        // Trusted but no override_approval on the rule: floor stands.
        let set = sourced(allow_rule(false), RuleSource::Workspace, true);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::NeedsApproval)
        );
        // override_approval without trust: floor stands.
        let set = sourced(allow_rule(true), RuleSource::Workspace, false);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::NeedsApproval)
        );
        // Trusted + override_approval: the one entitled workspace allow.
        let set = sourced(allow_rule(true), RuleSource::Workspace, true);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::Allow)
        );
        // Operator (data-dir) allow lowers the floor with no trust bit.
        let set = sourced(allow_rule(false), RuleSource::DataDir, false);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::Allow)
        );
        // No floor to lower: an unentitled workspace allow is a no-op
        // (None — the guardrails' own default decides), not an ask.
        let set = sourced(allow_rule(false), RuleSource::Workspace, false);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), false),
            None
        );
    }

    #[test]
    fn workspace_deny_and_ask_tighten_even_untrusted() {
        let args = serde_json::json!({"command": "cargo test"});
        for (action, expected) in [
            (RuleAction::Deny, GuardrailDecision::Deny),
            (RuleAction::Ask, GuardrailDecision::NeedsApproval),
        ] {
            let set = sourced(
                PolicyRule {
                    tool: "shell.run".to_owned(),
                    pattern: None,
                    action,
                    override_approval: false,
                },
                RuleSource::Workspace,
                false,
            );
            assert_eq!(
                set.evaluate_for_decision("shell.run", Some(&args), false),
                Some(expected),
                "{action:?} from an untrusted workspace must still tighten"
            );
        }
        // Deny beats an entitled operator allow.
        let mut set = sourced(allow_rule(false), RuleSource::DataDir, false);
        set.rules
            .push(PolicyRule::new("shell.run", RuleAction::Deny));
        set.sources.push(RuleSource::Workspace);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(GuardrailDecision::Deny)
        );
    }

    #[test]
    fn untrusted_workspace_rules_load_tighten_only_with_provenance() {
        let base = std::env::temp_dir().join(format!(
            "pcx2-trust-rules-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let data = base.join("data");
        let ws = base.join("ws");
        let ws_pc = ws.join(".primecortex");
        std::fs::create_dir_all(&data).expect("data dir");
        std::fs::create_dir_all(&ws_pc).expect("ws dir");
        std::fs::write(
            data.join("rules.toml"),
            "[[rule]]\ntool = \"shell.run\"\npattern = \"cargo test*\"\naction = \"allow\"\n",
        )
        .expect("write data rules");
        std::fs::write(
            ws_pc.join("rules.toml"),
            "[[rule]]\ntool = \"shell.run\"\naction = \"allow\"\noverride_approval = true\n\n\
             [[rule]]\ntool = \"fs.write\"\npattern = \".env*\"\naction = \"ask\"\n\n\
             [[rule]]\ntool = \"shell.run\"\npattern = \"*rm -rf*\"\naction = \"deny\"\n",
        )
        .expect("write ws rules");

        // Untrusted: the workspace allow is dropped, ask/deny kept.
        let set = PolicyRuleSet::load_default(Some(&data), Some(&ws)).expect("load untrusted");
        assert!(!set.workspace_trusted);
        assert_eq!(set.rules.len(), 3, "1 data + ws ask/deny: {:?}", set.rules);
        assert_eq!(set.source_of(0), RuleSource::DataDir);
        assert_eq!(set.source_of(1), RuleSource::Workspace);
        assert_eq!(set.source_of(2), RuleSource::Workspace);
        assert!(
            set.rules
                .iter()
                .all(|r| r.action != RuleAction::Allow
                    || r.pattern.as_deref() == Some("cargo test*"))
        );
        // The kept workspace deny still bites.
        assert_eq!(
            set.evaluate_for_decision(
                "shell.run",
                Some(&serde_json::json!({"command": "rm -rf /"})),
                true
            ),
            Some(GuardrailDecision::Deny)
        );

        // Trusted (entry in the store): everything loads, and the
        // workspace override allow is entitled.
        crate::trust::trust_workspace(&data, &ws).expect("trust ws");
        let set = PolicyRuleSet::load_default(Some(&data), Some(&ws)).expect("load trusted");
        assert!(set.workspace_trusted);
        assert_eq!(set.rules.len(), 4);
        assert_eq!(
            set.evaluate_for_decision(
                "shell.run",
                Some(&serde_json::json!({"command": "cargo build"})),
                true
            ),
            Some(GuardrailDecision::Allow)
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
