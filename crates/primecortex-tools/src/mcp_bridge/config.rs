//! MCP server configuration (TOML) and tool exposure modes (Blueprint §2.6).
//!
//! Exposure mirrors pi's MCP modes: `direct` tools are advertised to the
//! model verbatim (supported now), `deferred` tools are discoverable via
//! a search tool later, `codemode` composes them in a sandbox later, and
//! `hidden` tools are never advertised. Only `direct` registers tools
//! today; the other variants parse and validate so configs written
//! against the full surface fail honestly (`Unsupported` at registration
//! time) instead of silently exposing more than intended.

use primecortex_types::{PrimeCortexError, Result};
use std::collections::HashMap;

/// How an MCP server's tools are exposed to the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exposure {
    /// Tools advertised verbatim (supported now).
    #[default]
    Direct,
    /// Tools discoverable on demand via search (config-ready; not wired).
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

    /// Whether this mode can register tools today.
    #[must_use]
    pub const fn is_supported(&self) -> bool {
        matches!(self, Exposure::Direct)
    }
}

/// One stdio MCP server: command + args + extra env.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct McpServerConfig {
    /// Server name (tool-name prefix: `mcp.<server>.<tool>`).
    pub name: String,
    /// Executable to spawn (resolved on PATH by the client transport).
    pub command: String,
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
    /// Per-tool exposure overrides (tool name -> mode).
    #[serde(default)]
    pub tools: HashMap<String, Exposure>,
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
            if server.command.is_empty() {
                return Err(PrimeCortexError::InvalidInput(format!(
                    "mcp server {key:?} has an empty command"
                )));
            }
        }
        Ok(())
    }

    /// Expand `$VAR` references in a server's env values from the process
    /// environment. Unknown variables expand to empty (documented above).
    #[must_use]
    pub fn expand_env(&self, server: &McpServerConfig) -> HashMap<String, String> {
        server
            .env
            .iter()
            .map(|(k, v)| (k.clone(), expand_dollar_refs(v)))
            .collect()
    }
}

fn expand_dollar_refs(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + 1..];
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
        out.push_str(&std::env::var(&tail[..name_len]).unwrap_or_default());
        rest = &tail[name_len..];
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
    fn parses_toml_with_exposure_overrides() {
        let cfg = McpConfig::from_toml(SAMPLE).expect("parse");
        let echo = cfg.servers.get("echo").expect("echo");
        assert_eq!(echo.command, "primecortex-mcp-fake");
        assert_eq!(echo.args, ["--stdio"]);
        assert_eq!(echo.exposure, Exposure::Direct);
        assert_eq!(echo.exposure_for("anything"), Exposure::Direct);
        assert_eq!(echo.exposure_for("secret_tool"), Exposure::Hidden);
        assert!(echo.exposure.is_supported());
        assert!(!Exposure::Deferred.is_supported());
        assert!(!Exposure::Codemode.is_supported());
        assert!(!Exposure::Hidden.is_supported());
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
}
