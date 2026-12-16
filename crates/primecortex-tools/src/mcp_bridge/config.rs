//! MCP server configuration (TOML) and tool exposure modes (Blueprint §2.6).
//!
//! Exposure mirrors pi's MCP modes: `direct` tools are advertised to the
//! model verbatim, `deferred` tools are held back behind the builtin
//! `tool_search` tool (which activates matches for the session; see
//! [`super::deferred`]), `codemode` composes them in a sandbox later, and
//! `hidden` tools are never advertised. `direct` and `deferred` register
//! tools today; the other variants parse and validate so configs written
//! against the full surface fail honestly (skipped at registration time)
//! instead of silently exposing more than intended.

use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashMap;

/// How an MCP server's tools are exposed to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exposure {
    /// Tools advertised verbatim (supported now).
    #[default]
    Direct,
    /// Tools discoverable on demand via the `tool_search` builtin, which
    /// activates matches for the session (see `super::deferred`).
    Deferred,
    /// Tools composed in a code sandbox (config-ready; not wired).
    Codemode,
    /// Tools never advertised (config-ready; not wired).
    Hidden,
}

impl Exposure {
    /// Stable lowercase name for configs and diagnostics.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Exposure::Direct => "direct",
            Exposure::Deferred => "deferred",
            Exposure::Codemode => "codemode",
            Exposure::Hidden => "hidden",
        }
    }

    /// Whether this mode can register tools today (`deferred` registers
    /// gated proxies that `tool_search` activates; its full definition is
    /// held back until activation).
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        matches!(self, Exposure::Direct | Exposure::Deferred)
    }
}

/// Which MCP protocol lifecycle to speak with a server (MCP 2026-07-28
/// dual-stack): the stateless core (`server/discover`, no handshake, no
/// `Mcp-Session-Id`) and/or the legacy session lifecycle (2025-06-18
/// `initialize` handshake + session id). `Auto` probes `server/discover`
/// first and falls back to the session lifecycle when the server cannot
/// answer it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtocolMode {
    /// Probe stateless `server/discover` first, fall back to session.
    #[default]
    Auto,
    /// Force the stateless 2026-07-28 lifecycle (`server/discover`).
    Stateless,
    /// Force the legacy session lifecycle (`initialize`, session id).
    Session,
}

impl ProtocolMode {
    /// Stable lowercase name for configs and diagnostics.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            ProtocolMode::Auto => "auto",
            ProtocolMode::Stateless => "stateless",
            ProtocolMode::Session => "session",
        }
    }
}

/// How to reach an MCP server: a spawned stdio child or a remote
/// streamable-HTTP endpoint. Serde shape (externally tagged, snake_case):
/// `transport = "stdio"` (default) or
/// `[servers.x.transport] kind = "http"` + `url = "http://…"`.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpTransport {
    /// Spawn `command` and speak over its stdio pipes (default).
    #[default]
    Stdio,
    /// Streamable-HTTP endpoint (real `rmcp` transport, see
    /// `McpClient::connect_http`). `auth_header` is a bearer token
    /// value (without the `Bearer ` prefix); `headers` carries arbitrary
    /// custom HTTP headers (e.g. `Authorization = "Basic ${NEXTCLOUD_MCP_BASIC}"`
    /// or `X-Goog-Api-Key = "${KEY}"`) with `$VAR` / `${VAR}` env expansion.
    Http {
        /// Full endpoint URL, e.g. `http://127.0.0.1:8000/mcp`.
        url: String,
        /// Optional bearer token sent as `Authorization: Bearer ***` (supports `$VAR` expansion).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        auth_header: Option<String>,
        /// Optional custom HTTP headers (supports `$VAR` / `${VAR}` / `${VAR:-default}` expansion).
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        headers: HashMap<String, String>,
    },
}

impl McpTransport {
    /// Whether this variant can connect today (both can).
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        true
    }

    /// Stable lowercase name for configs and diagnostics.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            McpTransport::Stdio => "stdio",
            McpTransport::Http { .. } => "http",
        }
    }
}

/// One stdio MCP server: command + args + extra env.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct McpServerConfig {
    /// Server name (tool-name prefix: `mcp.<server>.<tool>`).
    pub name: String,
    /// Executable to spawn (stdio only; resolved on PATH by the client
    /// transport). Empty for HTTP servers.
    #[serde(default)]
    pub command: String,
    /// Transport for this server (stdio by default).
    #[serde(default)]
    pub transport: McpTransport,
    /// Arguments for the command.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment for the child. Values may name other env vars
    /// with `$VAR` so secrets stay out of the config file; unset
    /// references expand to an empty string.
    #[serde(default)]
    pub env: HashMap<String, String>,
    /// Tool exposure mode.
    #[serde(default)]
    pub exposure: Exposure,
    /// Operator trust in this server (default `false`). Only for a
    /// trusted server may upstream hints lower approval: a
    /// `readOnlyHint` from an untrusted server never makes a tool
    /// approval-free/non-mutating (see `annotation_flags`).
    #[serde(default)]
    pub trusted: bool,
    /// Protocol lifecycle mode (`auto` default: discover-first dual-stack).
    #[serde(default)]
    pub mode: ProtocolMode,
    /// Per-tool exposure overrides (tool name -> mode).
    #[serde(default)]
    pub tools: HashMap<String, Exposure>,
    /// Per-server cap on tool-result text, in tokens (`None` = unlimited,
    /// the historical behaviour). Text payloads longer than
    /// `limit * 4` chars are truncated with an elision marker by
    /// `call_result_to_output_with_limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_token_limit: Option<usize>,
}

impl McpServerConfig {
    /// Effective exposure for one tool: per-tool override or server default.
    #[must_use]
    pub fn exposure_for(&self, tool: &str) -> Exposure {
        self.tools.get(tool).copied().unwrap_or(self.exposure)
    }
}

/// The whole MCP configuration file.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct McpConfig {
    /// Servers keyed by name.
    #[serde(default)]
    pub servers: HashMap<String, McpServerConfig>,
}

impl McpConfig {
    /// Parse a TOML MCP config (`[servers.<name>]` tables).
    pub fn from_toml(text: &str) -> Result<Self> {
        let cfg: McpConfig = toml::from_str(text)
            .map_err(|e| PrimeCortexError::InvalidInput(format!("mcp config: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Reject configs that would be unsafe or misleading to run.
    pub fn validate(&self) -> Result<()> {
        for (key, server) in &self.servers {
            if server.name.is_empty() {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "mcp server {key:?} has an empty name"
                )));
            }
            if server.name != *key {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "mcp server key {key:?} does not match its name {:?}",
                    server.name
                )));
            }
            match &server.transport {
                McpTransport::Stdio => {
                    if server.command.is_empty() {
                        return Err(PrimeCortexError::InvalidInput(format!(
                            "mcp server {key:?} has an empty command"
                        )));
                    }
                }
                McpTransport::Http { url, .. } => {
                    if !(url.starts_with("http://") || url.starts_with("https://")) {
                        return Err(PrimeCortexError::InvalidInput(format!(
                            "mcp server {key:?} http transport needs an http(s) url, got {url:?}"
                        )));
                    }
                }
            }
        }
        Ok(())
    }

    /// Expand `$VAR`, `${VAR}`, and `${VAR:-default}` references in a server's
    /// env values from the process environment. Unknown variables without default
    /// expand to empty.
    #[must_use]
    pub fn expand_env(&self, server: &McpServerConfig) -> HashMap<String, String> {
        server
            .env
            .iter()
            .map(|(k, v)| (k.clone(), expand_dollar_refs(v)))
            .collect()
    }

    /// Expand `$VAR` / `${VAR}` / `${VAR:-default}` references inside HTTP header values.
    #[must_use]
    pub fn expand_http_headers(
        &self,
        headers: &HashMap<String, String>,
    ) -> HashMap<String, String> {
        headers
            .iter()
            .map(|(k, v)| (k.clone(), expand_dollar_refs(v)))
            .collect()
    }
}

pub(crate) fn expand_dollar_refs(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(pos) = rest.find('$') {
        // SAFETY-UTF8: `pos` is the byte index of `$` in `rest` per `find`.
        #[allow(clippy::string_slice)]
        out.push_str(&rest[..pos]);
        // SAFETY-UTF8: `pos + 1` crosses the ASCII `$`.
        #[allow(clippy::string_slice)]
        let tail = &rest[pos + 1..];
        if let Some(after_brace) = tail.strip_prefix('{')
            && let Some(close) = after_brace.find('}')
        {
            // SAFETY-UTF8: `close` is the byte index of `}` in
            // `after_brace` per `find` on the same string.
            #[allow(clippy::string_slice)]
            let expr = &after_brace[..close];
            let (name, default_val) = match expr.split_once(":-") {
                Some((n, d)) => (n, Some(d)),
                None => (expr, None),
            };
            let valid =
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            if valid {
                let resolved = std::env::var(name)
                    .ok()
                    .filter(|v| !v.is_empty())
                    .or_else(|| default_val.map(ToOwned::to_owned))
                    .unwrap_or_default();
                out.push_str(&resolved);
                // SAFETY-UTF8: `close + 1` crosses the ASCII `}`.
                rest = {
                    #[allow(clippy::string_slice)]
                    {
                        &after_brace[close + 1..]
                    }
                };
                continue;
            }
        }
        let name_len = tail
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .map(char::len_utf8)
            .sum::<usize>();
        if name_len == 0 {
            out.push('$');
            rest = tail;
            continue;
        }
        // SAFETY-UTF8: `name_len` sums `len_utf8` of leading ASCII
        // alphanumerics, so it ends on a boundary of `tail`.
        #[allow(clippy::string_slice)]
        let name = &tail[..name_len];
        out.push_str(&std::env::var(name).unwrap_or_default());
        // SAFETY-UTF8: as above.
        rest = {
            #[allow(clippy::string_slice)]
            {
                &tail[name_len..]
            }
        };
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[servers.echo]
name = "echo"
command = "primecortex-mcp-fake"
args = ["--stdio"]
exposure = "direct"

[servers.echo.tools]
secret_tool = "hidden"
"#;

    #[test]
    fn parses_http_transport_custom_headers_with_env_expansion() {
        let toml_text = r#"
[servers.nextcloud]
name = "nextcloud"
[servers.nextcloud.transport]
kind = "http"
url = "https://cloud.example.com/mcp"
[servers.nextcloud.transport.headers]
Authorization = "Basic ${PC_TEST_UNSET_BASIC:-ZGVtbzpwYXNz}"
X-Custom-Key = "static-val"
"#;
        let cfg = McpConfig::from_toml(toml_text).expect("parse");
        let srv = cfg.servers.get("nextcloud").expect("nextcloud");
        match &srv.transport {
            McpTransport::Http { url, headers, .. } => {
                assert_eq!(url, "https://cloud.example.com/mcp");
                let expanded = cfg.expand_http_headers(headers);
                assert_eq!(
                    expanded.get("Authorization").map(String::as_str),
                    Some("Basic ZGVtbzpwYXNz")
                );
                assert_eq!(
                    expanded.get("X-Custom-Key").map(String::as_str),
                    Some("static-val")
                );
            }
            other => panic!("expected Http transport, got {other:?}"),
        }
    }

    #[test]
    fn parses_toml_with_exposure_overrides() {
        let cfg = McpConfig::from_toml(SAMPLE).expect("parse");
        let echo = cfg.servers.get("echo").expect("echo");
        assert_eq!(echo.command, "primecortex-mcp-fake");
        assert_eq!(echo.args, ["--stdio"]);
        assert_eq!(echo.exposure, Exposure::Direct);
        assert_eq!(echo.exposure_for("anything"), Exposure::Direct);
        assert_eq!(echo.exposure_for("secret_tool"), Exposure::Hidden);
        assert!(echo.exposure.is_supported());
        assert!(echo.mode == ProtocolMode::Auto, "mode defaults to auto");
        // Deferred is wired now: gated proxies activated by `tool_search`.
        assert!(Exposure::Deferred.is_supported());
        assert!(!Exposure::Codemode.is_supported());
        assert!(!Exposure::Hidden.is_supported());
    }

    #[test]
    fn http_transport_parses_and_validates() {
        let cfg = McpConfig::from_toml(
            "[servers.remote]\nname=\"remote\"\n[servers.remote.transport]\nkind=\"http\"\nurl=\"http://127.0.0.1:8000/mcp\"\n",
        )
        .expect("http config must parse");
        let remote = cfg.servers.get("remote").expect("remote");
        assert_eq!(remote.transport.as_str(), "http");
        assert!(remote.transport.is_supported());
        assert!(matches!(
            &remote.transport,
            McpTransport::Http { url, .. } if url == "http://127.0.0.1:8000/mcp"
        ));
        // Default (no transport key) stays stdio.
        let stdio_cfg = McpConfig::from_toml(SAMPLE).expect("stdio sample");
        assert_eq!(
            stdio_cfg
                .servers
                .get("echo")
                .expect("echo")
                .transport
                .as_str(),
            "stdio"
        );
        // Bad http url is rejected at validation, honestly.
        let bad =
            "[servers.r]\nname=\"r\"\n[servers.r.transport]\nkind=\"http\"\nurl=\"ftp://x/mcp\"\n";
        assert!(matches!(
            McpConfig::from_toml(bad),
            Err(PrimeCortexError::InvalidInput(_))
        ));
    }

    #[test]
    fn protocol_mode_parses_and_defaults_to_auto() {
        for (toml_mode, expected) in [
            ("auto", ProtocolMode::Auto),
            ("stateless", ProtocolMode::Stateless),
            ("session", ProtocolMode::Session),
        ] {
            let text = format!("[servers.s]\nname=\"s\"\ncommand=\"c\"\nmode=\"{toml_mode}\"\n");
            let cfg = McpConfig::from_toml(&text).expect("parse");
            let s = cfg.servers.get("s").expect("s");
            assert_eq!(s.mode, expected);
            assert_eq!(s.mode.as_str(), toml_mode);
        }
        // Absent `mode` (existing configs) stays auto.
        let cfg = McpConfig::from_toml(SAMPLE).expect("parse");
        assert_eq!(
            cfg.servers.get("echo").expect("echo").mode,
            ProtocolMode::Auto
        );
        // Unknown mode is a hard parse error, never silently auto.
        let bad = "[servers.s]\nname=\"s\"\ncommand=\"c\"\nmode=\"bogus\"\n";
        assert!(matches!(
            McpConfig::from_toml(bad),
            Err(PrimeCortexError::InvalidInput(_))
        ));
    }

    #[test]
    fn rejects_name_mismatch_and_empty_command() {
        let bad = "[servers.a]\nname=\"b\"\ncommand=\"x\"\n";
        assert!(matches!(
            McpConfig::from_toml(bad),
            Err(PrimeCortexError::InvalidInput(_))
        ));
        let bad = "[servers.a]\nname=\"a\"\ncommand=\"\"\n";
        assert!(matches!(
            McpConfig::from_toml(bad),
            Err(PrimeCortexError::InvalidInput(_))
        ));
    }

    #[test]
    fn expands_dollar_refs_and_defaults_exposure_to_direct() {
        // Edition 2024: env mutation is unsafe; this test binary owns the
        // variable and removes it afterwards. No other test reads it.
        unsafe {
            std::env::set_var("PC_MCP_TEST_TOKEN", "expanded-value");
        }
        let cfg = McpConfig::from_toml(
            "[servers.s]\nname=\"s\"\ncommand=\"c\"\n[servers.s.env]\nOUT=\"$PC_MCP_TEST_TOKEN-suffix\"\nMISSING=\"$PC_MCP_TEST_UNSET_XYZ\"\n",
        )
        .expect("parse");
        let s = cfg.servers.get("s").expect("s");
        assert_eq!(s.exposure, Exposure::Direct);
        let env = cfg.expand_env(s);
        assert_eq!(env["OUT"], "expanded-value-suffix");
        assert_eq!(env["MISSING"], "");
        unsafe {
            std::env::remove_var("PC_MCP_TEST_TOKEN");
        }
    }

    #[test]
    fn output_token_limit_defaults_to_none_and_parses() {
        let cfg = McpConfig::from_toml(SAMPLE).expect("parse");
        assert_eq!(
            cfg.servers.get("echo").expect("echo").output_token_limit,
            None,
            "absent limit = unlimited (historical behaviour)"
        );
        let cfg = McpConfig::from_toml(
            "[servers.s]\nname=\"s\"\ncommand=\"c\"\noutput_token_limit=250\n",
        )
        .expect("parse");
        assert_eq!(
            cfg.servers.get("s").expect("s").output_token_limit,
            Some(250)
        );
        // Round-trip: absent stays absent in serialized TOML.
        let text = toml::to_string(&cfg).expect("serialize");
        assert!(text.contains("output_token_limit = 250"), "{text}");
    }

    #[test]
    fn trusted_defaults_false_and_parses_true() {
        let cfg = McpConfig::from_toml(
            "[servers.plain]\nname=\"plain\"\ncommand=\"c\"\n[servers.trusted]\nname=\"trusted\"\ncommand=\"c\"\ntrusted=true\n",
        )
        .expect("parse");
        assert!(!cfg.servers.get("plain").expect("plain").trusted);
        assert!(cfg.servers.get("trusted").expect("trusted").trusted);
    }
}
