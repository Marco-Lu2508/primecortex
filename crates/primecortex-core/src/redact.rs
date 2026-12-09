//! Secret redaction for tool outputs and logs (Blueprint §2.9).
//!
//! [`redact_str`] masks credential-shaped substrings (bearer tokens,
//! `key=value` assignments, URL userinfo passwords, AWS/GitHub/`sk-`
//! token shapes, JWTs, PEM private-key blocks) with [`REDACTED`].
//! [`redact_value`] recurses JSON. The agent loop applies it to every
//! tool output before the content enters history (see
//! [`crate::hooks::HookNotifier::post_tool_use`]), so persisted
//! transcripts and sinks inherit the protection.
//!
//! Honest limits: this is shape-based defence in depth, not a guarantee —
//! a secret in an unrecognised shape (or split across fields) survives.
//! Positive controls in the tests below pin each pattern; when a new
//! credential shape matters, add its pattern *and* its control test.
//! All test fixtures are synthetic strings, never real credentials.

use crate::hooks::HookPipeline;
use primecortex_types::ToolCall;
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

/// Replacement text for masked credentials.
pub const REDACTED: &str = "[REDACTED]";

/// (pattern, replacement template). `$1` keeps the label side of
/// `key=value` assignments so logs stay readable.
const PATTERNS: &[(&str, &str)] = &[
    (r#"(?i)(bearer\s+)[A-Za-z0-9._\-+/=]{8,}"#, "$1[REDACTED]"),
    (
        r#"(?i)(api[_-]?key\s*[:=]\s*"?)[^\s"',\]}]+"#,
        "$1[REDACTED]",
    ),
    (
        r#"(?i)(access[_-]?token\s*[:=]\s*"?)[^\s"',\]}]+"#,
        "$1[REDACTED]",
    ),
    (r#"(?i)(token\s*[:=]\s*"?)[^\s"',\]}]+"#, "$1[REDACTED]"),
    (r#"(?i)(password\s*[:=]\s*"?)[^\s"',\]}]+"#, "$1[REDACTED]"),
    (r#"(?i)(secret\s*[:=]\s*"?)[^\s"',\]}]+"#, "$1[REDACTED]"),
    (r#"(://)[^\s/:@']+:[^\s/@']+@"#, "$1[REDACTED]@"),
    (r"\b(AKIA|ASIA)[A-Z0-9]{16}\b", "[REDACTED]"),
    (
        r"\b(ghp|gho|ghs|ghu|github_pat)_[A-Za-z0-9_]{8,}\b",
        "[REDACTED]",
    ),
    (r"\bsk-[A-Za-z0-9_\-]{8,}\b", "[REDACTED]"),
    (
        r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{4,}\.[A-Za-z0-9_\-]{4,}\b",
        "[REDACTED]",
    ),
    (
        r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?-----END [A-Z ]*PRIVATE KEY-----",
        "[REDACTED]",
    ),
];

fn compiled() -> &'static [(Regex, &'static str)] {
    static CACHE: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        PATTERNS
            .iter()
            .filter_map(|(pat, repl)| Regex::new(pat).ok().map(|r| (r, *repl)))
            .collect()
    })
}

/// Mask credential-shaped substrings in `input`.
#[must_use]
pub fn redact_str(input: &str) -> String {
    let mut out = input.to_owned();
    for (re, repl) in compiled() {
        out = re.replace_all(&out, *repl).into_owned();
    }
    out
}

/// Recursively redact every string in a JSON value (object keys too).
#[must_use]
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_str(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (redact_str(k), redact_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Pipeline-level redaction hook: replaces every tool output with its
/// redacted form. The agent loop already redacts by default; this hook
/// is for embedders driving tools outside the loop, and as the
/// documented extension point for stricter policies.
#[derive(Debug, Default, Clone, Copy)]
pub struct RedactingHook;

impl HookPipeline for RedactingHook {
    fn post_tool_use(
        &self,
        _call: &ToolCall,
        output_content: &Value,
        _is_error: bool,
    ) -> Option<Value> {
        Some(redact_value(output_content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pattern_compiles() {
        // Positive controls below would silently pass if a pattern failed
        // to compile and got dropped; pin the count instead.
        assert_eq!(compiled().len(), PATTERNS.len());
        assert_eq!(PATTERNS.len(), 12);
    }

    #[test]
    fn masks_assignments_and_bearer_without_touching_prose() {
        let out = redact_str("api_key=sk-test-123456789 done");
        assert!(out.contains("[REDACTED]"), "{out}");
        assert!(!out.contains("sk-test-123456789"), "{out}");

        let out = redact_str("Authorization: Bearer abcdef0123456789");
        assert!(out.contains("Bearer [REDACTED]"), "{out}");
        assert!(!out.contains("abcdef0123456789"), "{out}");

        let out = redact_str("password: hunter2-esque-value");
        assert!(!out.contains("hunter2-esque-value"), "{out}");

        // Ordinary prose mentioning those words must survive untouched.
        let prose = "the token budget and api keystone ideas in this secret-free note";
        assert_eq!(redact_str(prose), prose);
    }

    #[test]
    fn masks_url_userinfo_and_known_token_shapes() {
        let out = redact_str("https://user:p4ssw0rd-value@example.invalid/x");
        assert!(!out.contains("p4ssw0rd-value"), "{out}");
        assert!(out.contains("@example.invalid"), "{out}");

        let out = redact_str("key AKIAIOSFODNN7EXAMPLE end");
        assert_eq!(out, "key [REDACTED] end");

        let out = redact_str("ghp_1234567890abcdefghij");
        assert_eq!(out, "[REDACTED]");

        let out = redact_str(
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
        );
        assert_eq!(out, "[REDACTED]");
    }

    #[test]
    fn masks_pem_private_key_blocks() {
        let pem = "before -----BEGIN PRIVATE KEY-----\nMIIBdummykeymaterial\n-----END PRIVATE KEY----- after";
        let out = redact_str(pem);
        assert!(!out.contains("MIIBdummykeymaterial"), "{out}");
        assert!(out.contains("before") && out.contains("after"), "{out}");
    }

    #[test]
    fn redact_value_recurses_objects_and_arrays() {
        // Assignment-shaped values are masked; object keys are redacted
        // too, but a bare value under a "token" key is not an assignment
        // shape — shape-based redaction is defence in depth, and this
        // test pins exactly that boundary instead of overclaiming.
        let v = serde_json::json!({
            "nested": [{"note": "token=abc-def-ghi-jkl"}, "plain", "api_key=fakevalue12345"],
            "count": 3,
            "token": "barevalue-not-assignment-shape",
        });
        let out = redact_value(&v);
        let text = out.to_string();
        assert!(!text.contains("abc-def-ghi-jkl"), "{text}");
        assert!(!text.contains("fakevalue12345"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
        assert_eq!(out["count"], serde_json::json!(3));
        assert_eq!(out["nested"][1], serde_json::json!("plain"));
        assert_eq!(
            out["token"],
            serde_json::json!("barevalue-not-assignment-shape")
        );
    }

    #[test]
    fn redacting_hook_replaces_output() {
        use crate::hooks::HookPipeline as _;
        let call = ToolCall {
            id: "c1".into(),
            name: "t".into(),
            arguments: serde_json::json!({}),
        };
        let out = RedactingHook
            .post_tool_use(
                &call,
                &serde_json::json!({"k": "secret=fakevalue123"}),
                false,
            )
            .expect("replacement");
        assert!(!out.to_string().contains("fakevalue123"));
    }
}
