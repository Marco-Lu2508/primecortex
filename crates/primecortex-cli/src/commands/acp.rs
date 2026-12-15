//! `serve --acp`/`acp` subcommand: the real ACP agent over stdio
//! (newline-delimited JSON-RPC; stdout is the wire).

use super::*;

/// Serve the ACP agent on stdin/stdout for this invocation.
// Real ACP agent: newline-delimited JSON-RPC over stdio
// (Dirigent / agent-client-protocol v1). stdout is the
// wire — nothing else may print there.
//
// Dirigent launches `primecortex serve --acp`; the bare
// `primecortex acp` spelling stays valid. `--acp` after
// `serve` is therefore accepted (and ignored beyond
// selecting this mode, which both spellings share).
pub(crate) async fn cmd_acp_serve(args: &[String]) -> anyhow::Result<()> {
    // Browser cleanup on command end (normal, error, panic unwind);
    // lives for the whole serve loop, dropped when it returns.
    let _browser_guard = BrowserCleanupGuard;
    let flags = parse_flags(args)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let cfg = agent_config(flags.reasoning.as_deref());
    let cwd = cwd(&flags);
    eprintln!(
        "PrimeCortex ACP ready (provider={}, model={}); serving JSON-RPC on stdin/stdout",
        provider.slug(),
        provider.default_model()
    );
    // Durable sessions: attach the data-dir session store so
    // session/load + resume replay history after a restart.
    // MCP tools from <data-dir>/mcp.toml join the registry;
    // `_mcp` owns the connections for the server's lifetime.
    let data = data_dir(&flags);
    let store = open_session_store(&data)?;
    let (tools, _mcp) = registry_with_mcp(&data).await?;
    let mut cfg = cfg;
    attach_learning(
        &mut cfg,
        &flags,
        &store,
        &data,
        pick_provider_for_review(&flags),
    );
    let server =
        Arc::new(build_acp_server(provider, tools, cfg, cwd, &flags).with_session_store(store));
    primecortex_acp::serve_stdio(server).await?;
    Ok(())
}
