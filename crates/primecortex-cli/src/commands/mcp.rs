//! `mcp` subcommand plus the `github` status/connect and `setup` wizard
//! entry points that share its MCP configuration surface.

use super::*;

/// Scan a local value flag (`--token`/`--auth`) from raw args
/// (CLI-23): accepts `--name value` and `--name=value` for any of
/// `names`; a present flag with a missing/empty value is an `Err`
/// naming the flag (never a silently token-less install).
pub(crate) fn scan_local_token(rest: &[String], names: &[&str]) -> Result<Option<String>, String> {
    for (i, arg) in rest.iter().enumerate() {
        for name in names {
            let bare = format!("--{name}");
            if arg == &bare {
                let value = rest
                    .get(i + 1)
                    .filter(|v| !v.is_empty() && !v.starts_with("--"));
                return match value {
                    Some(v) => Ok(Some(v.clone())),
                    None => Err(format!("flag {bare} requires a value")),
                };
            }
            if let Some(v) = arg.strip_prefix(&format!("{bare}=")) {
                if v.is_empty() {
                    return Err(format!("flag {bare} requires a non-empty value"));
                }
                return Ok(Some(v.to_owned()));
            }
        }
    }
    Ok(None)
}

/// Exit code for `mcp tools` (CLI-23): 1 when any server failed to
/// load, else 0.
#[must_use]
pub(crate) fn mcp_tools_exit_code(failures: usize) -> i32 {
    if failures > 0 { 1 } else { 0 }
}

/// `primecortex mcp tools|serve [--data-dir DIR] [--cwd DIR]`.
///
/// - `tools`: connect the servers configured in `<data_dir>/mcp.toml`,
///   list their tools (plus the built-ins), exit. No config file →
///   honest "no MCP servers configured" + built-in list, exit 0.
/// - `serve`: expose PrimeCortex's own tools as an MCP server over
///   stdio (stdout is the protocol wire; logs go to stderr). The
///   serve-time `--cwd` roots tool execution; approval-gated tools
///   are refused by the handler (see `mcp_bridge::serve`).
pub(crate) async fn cmd_mcp(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--direct`/`--deferred` (bool) and `--token`/`--auth` (value)
    // are mcp-local (scanned from the raw `rest` below); peel them
    // so the strict shared parser never sees them.
    let parser_args = peel_local_flags(rest, &["token", "auth"], &["direct", "deferred"]);
    let flags = parse_flags(&parser_args)?;
    let dir = data_dir(&flags);

    match sub {
        "tools" => {
            let config_path = mcp_config_path(&dir);
            if !config_path.exists() {
                println!(
                    "no MCP servers configured ({} does not exist yet)",
                    config_path.display()
                );
                println!("built-in tools:");
                for def in builtin_registry().definitions() {
                    println!("  {} — {}", def.name, def.description);
                }
                return Ok(());
            }
            let (tools, loaded) = registry_with_mcp(&dir).await?;
            println!("MCP config: {}", config_path.display());
            if loaded.reports.is_empty() && loaded.failures.is_empty() {
                println!("(config present but no servers configured)");
            }
            for (name, report) in &loaded.reports {
                println!(
                    "server {name}: {}",
                    report.negotiated.describe(report.requested_mode)
                );
                for tool in &report.registered {
                    println!("  {tool} (direct)");
                }
                for tool in &report.deferred {
                    println!("  {tool} (deferred — activate via tool_search)");
                }
                for (tool, mode) in &report.skipped {
                    println!("  {tool} (skipped: exposure {mode:?} not wired)");
                }
                if report.registered.is_empty()
                    && report.deferred.is_empty()
                    && report.skipped.is_empty()
                {
                    println!("  (no tools advertised)");
                }
            }
            for (name, error) in &loaded.failures {
                println!("server {name}: FAILED — {error}");
            }
            println!("built-in tools:");
            for def in tools
                .definitions()
                .into_iter()
                .filter(|d| !d.name.starts_with("mcp."))
            {
                println!("  {} — {}", def.name, def.description);
            }
            let exit_code = mcp_tools_exit_code(loaded.failures.len());
            loaded.close().await?;
            if exit_code != 0 {
                std::process::exit(exit_code);
            }
            Ok(())
        }
        "list" => {
            let items = primecortex_cli::integrations::list_mcp_summaries(&dir)?;
            if items.is_empty() {
                println!(
                    "no MCP servers configured in {} — run `primecortex mcp catalog` or `primecortex setup`",
                    mcp_config_path(&dir).display()
                );
                return Ok(());
            }
            for s in items {
                let auth = if s.has_auth {
                    format!(" auth={}", s.auth_preview)
                } else {
                    String::new()
                };
                let args_str = if s.args.is_empty() {
                    String::new()
                } else {
                    format!(" {}", s.args.join(" "))
                };
                println!(
                    "  {:<15} [{:<5}] {:<8} {}{}{}",
                    s.name, s.transport, s.exposure, s.target, args_str, auth
                );
            }
            Ok(())
        }
        "catalog" => {
            for p in primecortex_cli::integrations::MCP_PRESETS {
                let tok = if p.requires_token { " [token]" } else { "" };
                println!(
                    "  {:<14} ({:<5}) [{:<12}]{} — {}",
                    p.id, p.transport, p.category, tok, p.description
                );
            }
            println!("\nInstall any preset: primecortex mcp install <id> [--token TOKEN]");
            Ok(())
        }
        "install" => {
            let Some(preset_id) = flags.common.positional.first() else {
                eprintln!("usage: primecortex mcp install <preset-id> [--token TOKEN] [--direct]");
                std::process::exit(2);
            };
            let direct = rest.iter().any(|a| a == "--direct");
            let token = match scan_local_token(rest, &["token", "auth"]) {
                Ok(tok) => tok,
                Err(m) => exit_usage(&format!(
                    "usage: primecortex mcp install <preset-id> [--token TOKEN] [--direct]\n{m}"
                )),
            };
            let srv = primecortex_cli::integrations::install_mcp_preset(
                &dir,
                preset_id,
                token.as_deref(),
                if direct { Some(false) } else { None },
            )?;
            println!(
                "installed MCP preset `{}` into {} (exposure: {})",
                srv.name,
                mcp_config_path(&dir).display(),
                srv.exposure.as_str()
            );
            Ok(())
        }
        "add" => {
            if flags.common.positional.len() < 2 {
                eprintln!(
                    "usage: primecortex mcp add <name> <url-or-command> [args...] [--auth TOKEN] [--deferred]"
                );
                std::process::exit(2);
            }
            let name = &flags.common.positional[0];
            let target = &flags.common.positional[1];
            let extra_args: Vec<String> = flags.common.positional[2..].to_vec();
            let deferred = rest.iter().any(|a| a == "--deferred");
            let auth = match scan_local_token(rest, &["auth", "token"]) {
                Ok(tok) => tok,
                Err(m) => exit_usage(&format!(
                    "usage: primecortex mcp add <name> <url-or-command> [args...] [--auth TOKEN] [--deferred]\n{m}"
                )),
            };
            let srv = primecortex_cli::integrations::add_custom_mcp(
                &dir, name, target, extra_args, auth, deferred,
            )?;
            println!(
                "added MCP server `{}` ({}) to {}",
                srv.name,
                srv.transport.as_str(),
                mcp_config_path(&dir).display()
            );
            Ok(())
        }
        "remove" | "rm" => {
            let Some(name) = flags.common.positional.first() else {
                eprintln!("usage: primecortex mcp remove <name>");
                std::process::exit(2);
            };
            if primecortex_cli::integrations::remove_mcp_server(&dir, name)? {
                println!("removed MCP server `{name}`");
            } else {
                println!("MCP server `{name}` was not configured");
            }
            Ok(())
        }
        "resources" => {
            // Read-only: `mcp resources <server>` lists the server's
            // resources; `mcp resources <server> <uri>` also reads it.
            let Some(server_name) = flags.common.positional.first() else {
                eprintln!("usage: primecortex mcp resources <server> [uri]");
                std::process::exit(2);
            };
            let config_path = mcp_config_path(&dir);
            let Some(config) = primecortex_tools::mcp_bridge::load_mcp_config(&dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?
            else {
                eprintln!(
                    "no MCP servers configured ({} does not exist yet)",
                    config_path.display()
                );
                std::process::exit(2);
            };
            let Some(server_cfg) = config.servers.get(server_name).cloned() else {
                eprintln!(
                    "MCP server `{server_name}` is not configured in {}",
                    config_path.display()
                );
                std::process::exit(2);
            };
            let client = primecortex_tools::mcp_bridge::McpClient::connect(server_cfg)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match flags.common.positional.get(1) {
                Some(uri) => {
                    let result = client
                        .read_resource(uri)
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    print!(
                        "{}",
                        primecortex_tools::mcp_bridge::resource_result_to_text(&result)
                    );
                }
                None => {
                    let resources = client
                        .list_resources()
                        .await
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    if resources.is_empty() {
                        println!("(no resources advertised by `{server_name}`)");
                    }
                    for r in &resources {
                        let mime = r.mime_type.as_deref().unwrap_or("");
                        let desc = r.description.as_deref().unwrap_or("");
                        println!(
                            "  {} — {}{}",
                            r.uri,
                            r.name,
                            if mime.is_empty() {
                                String::new()
                            } else {
                                format!(" ({mime})")
                            }
                        );
                        if !desc.is_empty() {
                            println!("    {desc}");
                        }
                    }
                }
            }
            client.close().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            Ok(())
        }
        "serve" => {
            let serve_cwd = cwd(&flags);
            eprintln!(
                "primecortex mcp serve: exposing {} built-in tools over stdio (cwd={serve_cwd})",
                builtin_registry().definitions().len()
            );
            let server = primecortex_tools::mcp_bridge::PrimeCortexMcpServer::new(
                Arc::new(builtin_registry()),
                serve_cwd,
            );
            primecortex_tools::mcp_bridge::serve_stdio(server).await?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown mcp subcommand: {other}\nusage: primecortex mcp list|catalog|install|add|remove|tools|resources|serve [--data-dir DIR] [--cwd DIR]"
            );
            std::process::exit(2);
        }
    }
}

pub(crate) fn cmd_github(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--direct` is github-connect-local (scanned from the raw
    // `rest` below); peel it for the strict shared parser.
    let parser_args = peel_local_flags(rest, &[], &["direct"]);
    let flags = parse_flags(&parser_args)?;
    let dir = data_dir(&flags);
    match sub {
        "status" => {
            let st = primecortex_cli::integrations::github_status(&dir);
            println!(
                "github: connected={} source={} token={} mcp={} gh_cli={}",
                st.connected,
                st.source,
                if st.token_preview.is_empty() {
                    "none"
                } else {
                    &st.token_preview
                },
                st.mcp_enabled,
                st.gh_cli_available
            );
            Ok(())
        }
        "connect" => {
            let direct = rest.iter().any(|a| a == "--direct");
            let token = if let Some(tok) = flags.common.positional.first() {
                tok.clone()
            } else if let Some((tok, src)) =
                primecortex_cli::integrations::detect_ambient_github_token()
            {
                println!("detected GitHub token from {src}");
                tok
            } else {
                eprintln!(
                    "usage: primecortex github connect <PAT>\n\
                     (or log in with `gh auth login` / set GITHUB_TOKEN and run `primecortex github connect`)"
                );
                std::process::exit(2);
            };
            let st = primecortex_cli::integrations::connect_github(&dir, &token, direct)?;
            // CLI-17: the success message follows the recorded
            // status — a saved token without the MCP entry is an
            // error, never "connected … and enabled".
            if !st.mcp_enabled {
                eprintln!(
                    "error: GitHub token saved ({}) but the official GitHub Remote MCP entry is NOT enabled in {}; \
                     check `primecortex mcp list` / `primecortex github status`",
                    st.token_preview,
                    mcp_config_path(&dir).display()
                );
                std::process::exit(1);
            }
            println!(
                "connected GitHub ({}) and enabled official GitHub Remote MCP in {}",
                st.token_preview,
                mcp_config_path(&dir).display()
            );
            Ok(())
        }
        "disconnect" => {
            primecortex_cli::integrations::disconnect_github(&dir)?;
            println!("disconnected GitHub and removed github MCP entry");
            Ok(())
        }
        other => {
            eprintln!(
                "unknown github subcommand: {other}\nusage: primecortex github status|connect [PAT]|disconnect"
            );
            std::process::exit(2);
        }
    }
}

pub(crate) fn cmd_setup(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    primecortex_cli::integrations::run_setup_wizard(&dir)
}

#[cfg(test)]
mod mcp_token_scan_tests {
    use super::{mcp_tools_exit_code, scan_local_token};

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    /// CLI-23: `--token=…`/`--auth=…` forms are honoured, and a
    /// trailing value-less flag is an error, never a token-less
    /// install.
    #[test]
    fn scan_local_token_accepts_eq_and_rejects_missing() {
        let names = &["token", "auth"];
        assert_eq!(
            scan_local_token(&args(&["install", "github", "--token=abc"]), names).expect("eq form"),
            Some("abc".to_owned())
        );
        assert_eq!(
            scan_local_token(&args(&["--auth", "xyz"]), names).expect("space form"),
            Some("xyz".to_owned())
        );
        assert_eq!(
            scan_local_token(&args(&["install", "github"]), names).expect("absent"),
            None
        );
        let err = scan_local_token(&args(&["--token="]), names).expect_err("empty eq");
        assert!(err.contains("--token"), "{err}");
        let err = scan_local_token(&args(&["--token"]), names).expect_err("trailing");
        assert!(err.contains("--token"), "{err}");
        let err =
            scan_local_token(&args(&["--token", "--direct"]), names).expect_err("flag as value");
        assert!(err.contains("--token"), "{err}");
        assert_eq!(mcp_tools_exit_code(0), 0);
        assert_eq!(mcp_tools_exit_code(2), 1);
    }
}
