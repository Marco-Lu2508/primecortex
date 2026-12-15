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
        r#"(?i)(authorization\s*:\s*(?:basic|bearer)\s+)[^\s"',\]}]+"#,
        "$1[REDACTED]",
    ),
    (
        r#"(?i)((?:aws[_-]?secret(?:[_-]?access[_-]?key)?|aws[_-]?session[_-]?token)\s*[:=]\s*"?)[^\s"',\]}]+"#,
        "$1[REDACTED]",
    ),
    (
        r#"(?i)("(?:token|api[_-]?key|password|secret|access[_-]?token|refresh[_-]?token)"\s*:\s*")[^"]*"#,
        "$1[REDACTED]",
    ),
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

/// JSON object keys whose bare string values are credentials by
/// definition (spec T7B item 9: `token`, `api_key`, `password`,
/// `secret`, `access_token`, `refresh_token` — `-`/`_` and case
/// variants of the multi-word keys included). [`redact_value`]
/// replaces the whole value for these keys instead of relying on
/// assignment-shaped patterns inside the string.
const SECRET_VALUE_KEYS: &[&str] = &[
    "token",
    "api_key",
    "api-key",
    "apikey",
    "password",
    "secret",
    "access_token",
    "access-token",
    "accesstoken",
    "refresh_token",
    "refresh-token",
    "refreshtoken",
];

fn is_secret_value_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SECRET_VALUE_KEYS.contains(&lower.as_str())
}

/// Recursively redact every string in a JSON value (object keys too).
///
/// For object keys in [`SECRET_VALUE_KEYS`], a string value is
/// replaced wholesale with [`REDACTED`] — a bare JSON value under a
/// known secret key is a credential even though it has no
/// assignment shape. Non-string values under those keys are left
/// untouched (a numeric `token: 3` is a counter, not a credential).
#[must_use]
pub fn redact_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(redact_str(s)),
        Value::Array(items) => Value::Array(items.iter().map(redact_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| {
                    let v = if is_secret_value_key(k) && v.is_string() {
                        Value::String(REDACTED.to_owned())
                    } else {
                        redact_value(v)
                    };
                    (redact_str(k), v)
                })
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
        assert_eq!(PATTERNS.len(), 15);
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
        // too, and a bare value under a known secret key ("token") is a
        // credential by definition — replaced wholesale (spec T7B item 9,
        // previously pinned as a known gap).
        let v = serde_json::json!({
            "nested": [{"note": "token=abc-def-ghi-jkl"}, "plain", "api_key=fakevalue12345"],
            "count": 3,
            "token": "barevalue-not-assignment-shape",
        });
        let out = redact_value(&v);
        let text = out.to_string();
        assert!(!text.contains("abc-def-ghi-jkl"), "{text}");
        assert!(!text.contains("fakevalue12345"), "{text}");
        assert!(!text.contains("barevalue-not-assignment-shape"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
        assert_eq!(out["count"], serde_json::json!(3));
        assert_eq!(out["nested"][1], serde_json::json!("plain"));
        assert_eq!(out["token"], serde_json::json!("[REDACTED]"));
    }

    #[test]
    fn masks_aws_secret_assignments_and_basic_auth() {
        let out = redact_str("AWS_SECRET_ACCESS_KEY=fake-aws-secret-value-123");
        assert!(!out.contains("fake-aws-secret-value-123"), "{out}");
        assert!(out.contains("[REDACTED]"), "{out}");

        let out = redact_str("aws_secret_access_key: fake-aws-secret-value-456");
        assert!(!out.contains("fake-aws-secret-value-456"), "{out}");

        let out = redact_str("Authorization: Basic ZmFrZS1iYXNpYy1jcmVkcw==");
        assert!(!out.contains("ZmFrZS1iYXNpYy1jcmVkcw"), "{out}");
        assert!(out.contains("Basic [REDACTED]"), "{out}");
    }

    #[test]
    fn bare_json_values_under_secret_keys_are_redacted() {
        // In serialized JSON text the bare-value pattern keyed on the
        // quoted key covers it; in a Value the key-based rule covers it.
        let text = r#"{"token":"bare-json-secret-1","api_key":"bare-json-secret-2","note":"open"}"#;
        let out = redact_str(text);
        assert!(!out.contains("bare-json-secret-1"), "{out}");
        assert!(!out.contains("bare-json-secret-2"), "{out}");
        assert!(out.contains("\"open\""), "{out}");

        let v = serde_json::json!({
            "access_token": "bare-access-1",
            "refresh_token": "bare-refresh-1",
            "password": "bare-pass-1",
            "secret": "bare-secret-1",
            "API_KEY": "bare-upper-1",
            "token_count": 42,
            "nested": {"token": "bare-nested-1"},
        });
        let out = redact_value(&v);
        let text = out.to_string();
        for leaked in [
            "bare-access-1",
            "bare-refresh-1",
            "bare-pass-1",
            "bare-secret-1",
            "bare-upper-1",
            "bare-nested-1",
        ] {
            assert!(
                !text.contains(leaked),
                "secret key value must be redacted: {text}"
            );
        }
        // Non-secret keys and non-string values are untouched.
        assert_eq!(out["token_count"], serde_json::json!(42));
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
