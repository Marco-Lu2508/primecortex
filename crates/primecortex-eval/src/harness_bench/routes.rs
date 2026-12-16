//! Declarative fixture routes for the shared fixture server (T30):
//! a task's `site/routes.toml` may declare POST handlers (path,
//! required form fields, response template) and per-path delays.
//! The same config drives the in-process runner server and the
//! standalone `primecortex bench serve-fixtures` command, so both
//! arms serve byte-identical sites.
//!
//! Response templates substitute `{code}` (the per-seed
//! confirmation code, see [`confirmation_code`]) and
//! `{value:<field>}` (a submitted form field's value).

use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Per-seed confirmation code for form-POST fixture tasks:
/// `BNCH<seed%10000:04><(seed*7919+13)%10000:04>`. Deterministic,
/// documented here and in `docs/BENCHMARK-HERMES-ARM.md` so the
/// manual arm scores against the same value the server issued.
///
/// PROV-23: this deterministic derivation is kept ONLY for the
/// manual/standalone parity path (`serve-fixtures` +
/// `bench score --seed`, where an operator records the code the
/// server printed). The in-process library runner uses
/// [`random_confirmation_code`] per run instead — a model that
/// knows this public formula must not be able to forge the proof
/// that the form round-trip happened.
#[must_use]
pub fn confirmation_code(seed: u64) -> String {
    let a = seed % 10_000;
    let b = (seed.wrapping_mul(7_919).wrapping_add(13)) % 10_000;
    format!("BNCH{a:04}{b:04}")
}

/// Fresh unpredictable per-run confirmation code (PROV-23):
/// `BNCH` + 8 decimal digits from OS randomness. Issued by the
/// fixture server for in-process runs and recorded by the runner
/// for its scorer; knowing the public seed formula yields nothing.
#[must_use]
pub fn random_confirmation_code() -> String {
    let hex = crate::scenario::random_hex();
    let prefix = u32::from_str_radix(hex.get(..8).unwrap_or("0"), 16).unwrap_or(0);
    format!("BNCH{:08}", prefix % 100_000_000)
}

/// One declarative POST route from `site/routes.toml`.
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureRoute {
    /// HTTP method (only `POST` routes are declarative; matching is
    /// case-insensitive).
    pub method: String,
    /// URL path without query (`/reserve`).
    pub path: String,
    /// Form fields that must be present and non-empty.
    #[serde(default)]
    pub required: Vec<String>,
    /// Response body template (`{code}`, `{value:<field>}`).
    #[serde(default)]
    pub response: String,
    /// Response status line code (default 200).
    #[serde(default = "default_status")]
    pub status: u16,
}

fn default_status() -> u16 {
    200
}

/// One per-path delay from `site/routes.toml` (applied before the
/// response is written, any method).
#[derive(Debug, Clone, Deserialize)]
pub struct FixtureDelay {
    /// URL path without query.
    pub path: String,
    /// Delay before responding, milliseconds.
    pub delay_ms: u64,
}

/// Parsed `site/routes.toml` (absent file = no routes, no delays).
#[derive(Debug, Clone, Default, Deserialize)]
pub struct RoutesToml {
    /// Declarative routes.
    #[serde(default, rename = "routes")]
    pub routes: Vec<FixtureRoute>,
    /// Per-path delays.
    #[serde(default, rename = "delays")]
    pub delays: Vec<FixtureDelay>,
}

impl RoutesToml {
    /// Load `<site_dir>/routes.toml`; a missing file is an empty
    /// config (v2 sites keep working unchanged).
    ///
    /// # Errors
    /// Returns an error string when the file exists but is invalid.
    pub fn load(site_dir: &Path) -> Result<Self, String> {
        let path = site_dir.join("routes.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text)
                .map_err(|e| format!("routes.toml at {} is invalid: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("routes.toml at {} unreadable: {e}", path.display())),
        }
    }

    /// Route matching `method` + `path` (query already stripped),
    /// if one is declared.
    #[must_use]
    pub fn route_for(&self, method: &str, path: &str) -> Option<&FixtureRoute> {
        self.routes
            .iter()
            .find(|r| r.method.eq_ignore_ascii_case(method) && r.path == path)
    }

    /// Delay configured for `path`, if any.
    #[must_use]
    pub fn delay_for(&self, path: &str) -> Option<std::time::Duration> {
        self.delays
            .iter()
            .find(|d| d.path == path)
            .map(|d| std::time::Duration::from_millis(d.delay_ms))
    }
}

/// Render a route response template: `{code}` → the code this
/// server issued for the run,
/// `{value:<field>}` → the submitted form value (empty when the
/// field was not submitted).
#[must_use]
pub fn render_template(template: &str, fields: &BTreeMap<String, String>, code: &str) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        // SAFETY-UTF8: `open` is the byte index of `{` in `rest` per `find`.
        #[allow(clippy::string_slice)]
        out.push_str(&rest[..open]);
        // SAFETY-UTF8: `open + 1` crosses the ASCII `{`.
        #[allow(clippy::string_slice)]
        let tail = &rest[open + 1..];
        let Some(close) = tail.find('}') else {
            out.push('{');
            out.push_str(tail);
            return out;
        };
        // SAFETY-UTF8: `close` is the byte index of `}` in `tail` per `find`.
        #[allow(clippy::string_slice)]
        let token = &tail[..close];
        if token == "code" {
            out.push_str(code);
        } else if let Some(field) = token.strip_prefix("value:") {
            out.push_str(fields.get(field).map_or("", String::as_str));
        } else {
            out.push('{');
            out.push_str(token);
            out.push('}');
        }
        // SAFETY-UTF8: `close + 1` crosses the ASCII `}`.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &tail[close + 1..]
            }
        };
    }
    out.push_str(rest);
    out
}

/// Percent-decode one form component (`+` = space), lossy on bad
/// escapes (the raw bytes pass through).
fn decode_component(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = |b: u8| -> Option<u8> {
                    match b {
                        b'0'..=b'9' => Some(b - b'0'),
                        b'a'..=b'f' => Some(b - b'a' + 10),
                        b'A'..=b'F' => Some(b - b'A' + 10),
                        _ => None,
                    }
                };
                match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                    (Some(hi), Some(lo)) => {
                        out.push(hi * 16 + lo);
                        i += 3;
                    }
                    _ => {
                        out.push(bytes[i]);
                        i += 1;
                    }
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Parse an `application/x-www-form-urlencoded` body into fields.
#[must_use]
pub fn parse_form_body(body: &str) -> BTreeMap<String, String> {
    let mut fields = BTreeMap::new();
    for pair in body.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        fields.insert(decode_component(k), decode_component(v));
    }
    fields
}

/// Panic-proof: multi-byte chars inside template tokens.
#[cfg(test)]
mod utf8_smoke_tests {
    use super::*;

    #[test]
    fn render_template_survives_multibyte_text() {
        let fields = BTreeMap::from([("ä".to_owned(), "♣😀".to_owned())]);
        let out = render_template("ä {value:ä} {code} {value:missing} 中", &fields, "C♣D");
        assert!(out.contains("♣😀"), "{out}");
        assert!(out.contains("C♣D"), "{out}");
        assert!(out.contains("中"), "{out}");
    }
}
