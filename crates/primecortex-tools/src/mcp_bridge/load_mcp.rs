//! Load MCP servers from `<data_dir>/mcp.toml` and register their tools.
//!
//! CLI wiring contract:
//! - No config file at all → honestly empty (no error, no tools): a
//!   fresh install simply has no MCP servers.
//! - Config present but unparsable/invalid → hard error naming the
//!   file (fail loudly instead of silently running without the MCP
//!   tools the operator configured).
//! - Each server is connected (`stdio` spawn or streamable HTTP) and
//!   its direct-exposure tools registered as `mcp.<server>.<tool>`.
//!   A server that fails to connect is reported and skipped — it must
//!   never take the agent down with it.
//!
//! Lifetime: [`LoadedMcp`] owns the [`McpClient`]s. The registered
//! tools hold `Peer` clones whose service task lives inside the
//! client; dropping the client closes the connection. Callers keep
//! the handle alive for the whole agent session and close it on exit.

use super::client::{McpClient, RegisterReport};
use super::config::{McpConfig, McpServerConfig};
use super::deferred::DeferredStore;
use crate::registry::ToolRegistry;
use primecortex_types::{PrimeCortexError, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// File name of the MCP config inside the data dir.
pub const MCP_CONFIG_NAME: &str = "mcp.toml";

/// The config path for a data dir: `<data_dir>/mcp.toml`.
#[must_use]
pub fn mcp_config_path(data_dir: &Path) -> PathBuf {
    data_dir.join(MCP_CONFIG_NAME)
}

/// Read and parse `<data_dir>/mcp.toml`.
///
/// `Ok(None)` when the file does not exist (honestly empty config);
/// `Err` when it exists but cannot be read or parsed.
pub fn load_mcp_config(data_dir: &Path) -> Result<Option<McpConfig>> {
    let path = mcp_config_path(data_dir);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(Some(McpConfig::from_toml(&text).map_err(|e| {
            PrimeCortexError::InvalidInput(format!("{}: {e}", path.display()))
        })?)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(PrimeCortexError::Storage(format!(
            "read {}: {e}",
            path.display()
        ))),
    }
}

/// Servers kept live by a [`load_mcp_into`] call. Dropping this handle
/// drops the clients (closing stdio children / HTTP sessions); use
/// [`LoadedMcp::close`] for a graceful shutdown at process exit.
pub struct LoadedMcp {
    clients: Vec<McpClient>,
    /// Per-server registration outcomes (connected servers only).
    pub reports: Vec<(String, RegisterReport)>,
    /// Servers that failed to connect: `(name, error)`.
    pub failures: Vec<(String, String)>,
    /// Session-shared store of deferred tool definitions (proxies and
    /// the `tool_search` builtin share this one store).
    pub deferred_store: Arc<DeferredStore>,
}

impl LoadedMcp {
    /// Whether any MCP tool was registered or held deferred.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reports
            .iter()
            .all(|(_, r)| r.registered.is_empty() && r.deferred.is_empty())
    }

    /// Names of deferred tools held back behind `tool_search`, sorted.
    #[must_use]
    pub fn deferred_tool_names(&self) -> Vec<String> {
        self.deferred_store.names()
    }

    /// Gracefully close every connected server, concurrently and
    /// time-bounded per server (EXT-22): one wedged server must neither
    /// block nor skip closing the rest.
    pub async fn close(mut self) -> Result<()> {
        let clients = std::mem::take(&mut self.clients);
        let results = futures::future::join_all(clients.into_iter().map(|client| async move {
            let name = client.server_config().name.clone();
            let res = client.close().await;
            (name, res)
        }))
        .await;
        for (name, res) in results {
            if let Err(e) = res {
                eprintln!("warning: closing mcp server {name}: {e}");
            }
        }
        Ok(())
    }
}

/// Connect every configured server and register its direct tools into
/// `registry`. Missing config file → empty [`LoadedMcp`], no error.
pub async fn load_mcp_into(data_dir: &Path, registry: &mut ToolRegistry) -> Result<LoadedMcp> {
    let Some(config) = load_mcp_config(data_dir)? else {
        return Ok(LoadedMcp {
            clients: Vec::new(),
            reports: Vec::new(),
            failures: Vec::new(),
            deferred_store: Arc::new(DeferredStore::new()),
        });
    };
    load_mcp_config_into(&config, registry).await
}

/// Connect the given config's servers (one by one; a failing server
/// is recorded in `failures` and skipped, never fatal).
pub async fn load_mcp_config_into(
    config: &McpConfig,
    registry: &mut ToolRegistry,
) -> Result<LoadedMcp> {
    // Deterministic order: HashMap iteration is unordered, and tool
    // registration order should not depend on hashing.
    let mut servers: Vec<McpServerConfig> = config.servers.values().cloned().collect();
    servers.sort_by(|a, b| a.name.cmp(&b.name));

    let mut loaded = LoadedMcp {
        clients: Vec::new(),
        reports: Vec::new(),
        failures: Vec::new(),
        deferred_store: Arc::new(DeferredStore::new()),
    };
    for server in servers {
        let name = server.name.clone();
        match McpClient::connect(server).await {
            Ok(mut client) => {
                // One shared deferred store for the whole session: every
                // server's gated proxies and the single `tool_search`
                // builtin (registered by `register_into`) share it.
                client.set_deferred_store(loaded.deferred_store.clone());
                match client.register_into(registry).await {
                    Ok(report) => {
                        loaded.reports.push((name, report));
                        loaded.clients.push(client);
                    }
                    Err(e) => {
                        loaded.failures.push((name, e.to_string()));
                    }
                }
            }
            Err(e) => {
                loaded.failures.push((name, e.to_string()));
            }
        }
    }
    Ok(loaded)
}

#[cfg(test)]
#[path = "load_mcp_tests.rs"]
mod tests;
