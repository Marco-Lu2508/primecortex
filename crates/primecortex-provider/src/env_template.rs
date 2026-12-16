//! Clean `${ENV_VAR}` and `${ENV_VAR:-default}` templating for provider & MCP configs.
//!
//! Shared configs never need plaintext secrets: any string field containing `${VAR_NAME}`
//! is resolved deterministically at runtime from the process environment without logging
//! or writing expanded secret values back to disk.

use primecortex_types::{PrimeCortexError, Result};

/// Expand `${VAR}` and `${VAR:-default}` references using a custom lookup function.
///
/// Strict mode: an unset variable without a `:-default` returns an honest error naming
/// the missing variable (never the secret value of any other variable).
pub fn expand_env_with<F>(input: &str, mut lookup: F) -> Result<String>
where
    F: FnMut(&str) -> Option<String>,
{
    if !input.contains("${") {
        return Ok(input.to_owned());
    }
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${") {
        // SAFETY-UTF8: `start`/`start+2` per `find("${")` on `rest`.
        #[allow(clippy::string_slice)]
        let (before, after) = (&rest[..start], &rest[start + 2..]);
        out.push_str(before);
        let Some(end) = after.find('}') else {
            // Unclosed `${` — keep literal verbatim.
            out.push_str("${");
            rest = after;
            continue;
        };
        // SAFETY-UTF8: `end` per `find('}')` on `after`.
        #[allow(clippy::string_slice)]
        let expr = &after[..end];
        let (var_name, default_val) = match expr.split_once(":-") {
            Some((k, d)) => (k, Some(d)),
            None => (expr, None),
        };
        if !is_valid_env_name(var_name) {
            out.push_str("${");
            out.push_str(expr);
            out.push('}');
            // SAFETY-UTF8: `end + 1` crosses ASCII `}`.
            #[allow(clippy::string_slice)]
            let next = &after[end + 1..];
            rest = next;
            continue;
        }
        match lookup(var_name).filter(|v| !v.is_empty()) {
            Some(val) => out.push_str(&val),
            None => match default_val {
                Some(def) => out.push_str(def),
                None => {
                    return Err(PrimeCortexError::InvalidInput(format!(
                        "environment variable `${{{var_name}}}` is not set"
                    )));
                }
            },
        }
        // SAFETY-UTF8: `end + 1` crosses ASCII `}`.
        #[allow(clippy::string_slice)]
        let next = &after[end + 1..];
        rest = next;
    }
    out.push_str(rest);
    Ok(out)
}

/// Expand `${VAR}` / `${VAR:-default}` against `std::env::var` (strict: errors on missing var without default).
pub fn expand_env_templates(input: &str) -> Result<String> {
    expand_env_with(input, |k| std::env::var(k).ok())
}

/// Best-effort expansion: resolves set variables and defaults, leaving unset variables
/// as empty string (ideal for optional fields like headers or custom base URLs).
#[must_use]
pub fn expand_env_templates_lossy(input: &str) -> String {
    expand_env_with(input, |k| {
        std::env::var(k).ok().or_else(|| Some(String::new()))
    })
    .unwrap_or_else(|_| input.to_owned())
}

fn is_valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn expands_vars_defaults_and_rejects_missing_without_default() {
        let mut env = HashMap::new();
        env.insert("API_HOST".to_owned(), "api.example.test".to_owned());
        env.insert("API_KEY".to_owned(), "tok-123".to_owned());

        let expanded = expand_env_with(
            "https://${API_HOST}/v1?region=${REGION:-europe-west4}&k=${API_KEY}",
            |k| env.get(k).cloned(),
        )
        .expect("expand");
        assert_eq!(
            expanded,
            "https://api.example.test/v1?region=europe-west4&k=tok-123"
        );

        // Literal without `${` is untouched
        assert_eq!(
            expand_env_with("plain-value", |_| None).expect("plain"),
            "plain-value"
        );

        // Missing variable without default fails clearly
        let err = expand_env_with("Bearer ${MISSING_SECRET}", |k| env.get(k).cloned())
            .unwrap_err()
            .to_string();
        assert!(err.contains("MISSING_SECRET"));
    }
}

#[cfg(test)]
#[path = "env_template_utf8_tests.rs"]
mod utf8_smoke_tests;
