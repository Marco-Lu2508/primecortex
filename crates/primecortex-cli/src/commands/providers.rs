//! `providers`/`connect` and `oauth` subcommands.

use super::*;

pub(crate) fn cmd_providers(args: &[String], direct_connect: bool) -> anyhow::Result<()> {
    use std::io::IsTerminal;
    let (sub, rest): (&str, &[String]) = if direct_connect {
        ("connect", args)
    } else {
        let s = args.first().map(String::as_str).unwrap_or("list");
        let r: &[String] = if args.is_empty() { &[] } else { &args[1..] };
        (s, r)
    };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let mut cfg = ProvidersConfig::load(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" | "catalog" => {
            for c in cfg.custom_providers.values() {
                let active = if cfg.active_provider.as_deref() == Some(c.id.as_str()) {
                    "*"
                } else {
                    " "
                };
                println!(
                    "{active} {:<16} {:<24} [custom   ] wire={:<16} model={} url={}",
                    c.id,
                    c.name,
                    c.wire.as_str(),
                    c.default_model,
                    c.base_url
                );
            }
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            for spec in PROVIDER_CATALOG {
                let status = cfg.status_label(spec);
                let active = if cfg.active_provider.as_deref() == Some(spec.id) {
                    "*"
                } else {
                    " "
                };
                let key_preview = cfg
                    .effective_key(spec)
                    .map(|k| format!(" key={}", mask_key(&k)))
                    .unwrap_or_default();
                if let Err(e) = writeln!(
                    out,
                    "{active} {:<16} {:<24} [{:<9}] wire={:<16} model={}{}",
                    spec.id,
                    spec.name,
                    status,
                    spec.wire.as_str(),
                    cfg.effective_model(spec),
                    key_preview
                ) {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(e.into());
                }
            }
            Ok(())
        }
        "connect" => {
            let Some(id) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect <id> [--base-url URL] [--model M]\n\
                     run `primecortex providers list` for all supported IDs (or use Ctrl-P in `primecortex`)."
                );
                std::process::exit(2);
            };
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}` — run `primecortex providers list`");
                std::process::exit(2);
            };
            let key = if let Some(inline_key) = flags.positional.get(1) {
                inline_key.clone()
            } else if spec.key_optional {
                String::new()
            } else if std::io::stdin().is_terminal() {
                eprint!(
                    "API key for {} ({}; leave blank to keep existing/env): ",
                    spec.name, spec.env_var
                );
                use std::io::Write;
                let _ = std::io::stderr().flush();
                // CLI-19: no echo for the key on a TTY.
                let mut stdin = std::io::stdin().lock();
                primecortex_cli::read_secret_line_from(&mut stdin)?.trim().to_owned()
            } else {
                let mut stdin = std::io::stdin().lock();
                primecortex_cli::read_secret_line_from(&mut stdin)?.trim().to_owned()
            };
            cfg.connect_provider(
                spec.id,
                key.clone(),
                flags.base_url.clone(),
                flags.model.clone(),
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected `{}` (model={}, saved 0600 at {})",
                spec.id,
                cfg.effective_model(spec),
                path.display()
            );
            Ok(())
        }
        "connect-custom" => {
            let Some(slug) = flags.positional.first() else {
                eprintln!(
                    "usage: primecortex providers connect-custom <slug> <base_url> [api_key] [--model M] [--base-url URL]"
                );
                std::process::exit(2);
            };
            let base_url = flags
                .base_url
                .clone()
                .or_else(|| flags.positional.get(1).cloned())
                .unwrap_or_default();
            if base_url.trim().is_empty() {
                eprintln!("connect-custom requires <base_url> or --base-url URL");
                std::process::exit(2);
            }
            let api_key = flags.positional.get(2).cloned().unwrap_or_default();
            let model = flags.model.clone().unwrap_or_else(|| "default".to_owned());
            let wire_str = flags
                .positional
                .get(3)
                .map(String::as_str)
                .unwrap_or("chat_completions");
            let wire = match wire_str {
                "responses" => primecortex_provider::catalog::WireKind::Responses,
                "messages" => primecortex_provider::catalog::WireKind::Messages,
                "gemini" => primecortex_provider::catalog::WireKind::Gemini,
                "vertex" => primecortex_provider::catalog::WireKind::Vertex,
                "azure_foundry" | "foundry" | "azure" => {
                    primecortex_provider::catalog::WireKind::AzureFoundry
                }
                _ => primecortex_provider::catalog::WireKind::ChatCompletions,
            };
            cfg.save_custom_provider(
                primecortex_provider::catalog::CustomProviderSpec {
                    id: slug.clone(),
                    name: slug.clone(),
                    wire,
                    base_url,
                    api_key,
                    default_model: model.clone(),
                    enabled: true,
                    allowed_models: None,
                    only_discovered: false,
                },
                true,
            )
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            let path = cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "connected custom provider `{slug}` (model={model}, saved 0600 at {})",
                path.display()
            );
            Ok(())
        }
        "use" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers use <id> [--model M]");
                std::process::exit(2);
            };
            let slug_norm = id.trim().to_ascii_lowercase();
            if let Some(custom) = cfg.custom_providers.get(&slug_norm).cloned() {
                cfg.active_provider = Some(custom.id.clone());
                cfg.active_model = Some(
                    flags
                        .model
                        .clone()
                        .unwrap_or_else(|| custom.default_model.clone()),
                );
                cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
                println!(
                    "active provider set to custom `{}` (model={})",
                    custom.id,
                    cfg.active_model.as_deref().unwrap_or(&custom.default_model)
                );
                return Ok(());
            }
            let Some(spec) = find_provider(id) else {
                eprintln!("unknown provider `{id}`");
                std::process::exit(2);
            };
            cfg.active_provider = Some(spec.id.to_owned());
            if let Some(m) = &flags.model {
                cfg.active_model = Some(m.clone());
            } else if cfg.active_model.is_none() {
                cfg.active_model = Some(cfg.effective_model(spec));
            }
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "active provider set to `{}` (model={})",
                spec.id,
                cfg.effective_model(spec)
            );
            Ok(())
        }
        "remove" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex providers remove <id>");
                std::process::exit(2);
            };
            let removed = cfg.remove_provider(id);
            cfg.save(&dir).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed saved credentials for `{id}`")
                } else {
                    format!("no saved credentials for `{id}`")
                }
            );
            Ok(())
        }
        other => {
            eprintln!("unknown providers subcommand: {other}");
            std::process::exit(2);
        }
    }
}

pub(crate) async fn cmd_oauth(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" | "status" => {
            let store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            for p in primecortex_provider::oauth::OAUTH_PROFILES {
                let status = if store.get(p.provider_id).is_some() {
                    "connected"
                } else {
                    "not connected"
                };
                println!("{:<14} {:<30} [{}]", p.provider_id, p.label, status);
            }
        }
        "start" | "login" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!(
                    "usage: primecortex oauth start <provider> (openai-codex|anthropic|google|kiro)"
                );
            };
            let Some(prof) = primecortex_provider::oauth::find_oauth_profile(pid) else {
                anyhow::bail!("no OAuth profile for provider {pid}");
            };
            let sess = primecortex_provider::oauth::start_pkce_session(prof, None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("provider:      {}", prof.provider_id);
            println!("authorize_url: {}", sess.authorize_url);
            println!("redirect_uri:  {}", sess.redirect_uri);
            println!("note:          {}", prof.note);
        }
        "logout" => {
            let Some(pid) = rest.first() else {
                anyhow::bail!("usage: primecortex oauth logout <provider>");
            };
            let mut store =
                primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
            let removed = store
                .remove(pid, &dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("oauth logout {pid}: removed={removed}");
        }
        other => anyhow::bail!("unknown oauth subcommand {other:?} (list|start|logout)"),
    }
    Ok(())
}
