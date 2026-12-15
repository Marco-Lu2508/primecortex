//! `mcp` subcommand plus the `github` status/connect and `setup` wizard
//! entry points that share its MCP configuration surface.

use super::*;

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
            loaded.close().await?;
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
            let Some(preset_id) = flags.positional.first() else {
                eprintln!("usage: primecortex mcp install <preset-id> [--token TOKEN] [--direct]");
                std::process::exit(2);
            };
            let direct = rest.iter().any(|a| a == "--direct");
            let token = rest
                .windows(2)
                .find(|w| w[0] == "--token" || w[0] == "--auth")
                .map(|w| w[1].as_str());
            let srv = primecortex_cli::integrations::install_mcp_preset(
                &dir,
                preset_id,
                token,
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
            if flags.positional.len() < 2 {
                eprintln!(
                    "usage: primecortex mcp add <name> <url-or-command> [args...] [--auth TOKEN] [--deferred]"
                );
                std::process::exit(2);
            }
            let name = &flags.positional[0];
            let target = &flags.positional[1];
            let extra_args: Vec<String> = flags.positional[2..].to_vec();
            let deferred = rest.iter().any(|a| a == "--deferred");
            let auth = rest
                .windows(2)
                .find(|w| w[0] == "--auth" || w[0] == "--token")
                .map(|w| w[1].clone());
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
            let Some(name) = flags.positional.first() else {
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
            let Some(server_name) = flags.positional.first() else {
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
            match flags.positional.get(1) {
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
            let token = if let Some(tok) = flags.positional.first() {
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
