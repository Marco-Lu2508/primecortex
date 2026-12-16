//! `plugins` subcommand: catalog/install/enable/disable/remove/init.

use super::*;

pub(crate) fn cmd_plugins(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    match sub {
        "list" => {
            let list = primecortex_orchestrate::PluginStore::list(&dir)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            for p in list {
                println!(
                    "{} ({})  enabled={} — {}",
                    p.name, p.version, p.enabled, p.description
                );
            }
            Ok(())
        }
        "catalog" => {
            for p in primecortex_orchestrate::PluginStore::catalog() {
                println!("{} ({}) — {}", p.name, p.version, p.description);
            }
            Ok(())
        }
        "install" => {
            let Some(target) = flags.common.positional.first() else {
                eprintln!("usage: primecortex plugins install <catalog-name|path-to-plugin>");
                std::process::exit(2);
            };
            let path = Path::new(target);
            let installed = if path.exists() {
                primecortex_orchestrate::PluginStore::install_from_path(&dir, path)
            } else {
                primecortex_orchestrate::PluginStore::install_from_catalog(&dir, target)
            }
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "installed plugin `{}` ({})",
                installed.name, installed.version
            );
            Ok(())
        }
        "enable" | "disable" => {
            let Some(name) = flags.common.positional.first() else {
                eprintln!("usage: primecortex plugins {sub} <name>");
                std::process::exit(2);
            };
            let enabled = sub == "enable";
            let updated = primecortex_orchestrate::PluginStore::set_enabled(&dir, name, enabled)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("plugin `{}` enabled={}", updated.name, updated.enabled);
            Ok(())
        }
        "remove" => {
            let Some(name) = flags.common.positional.first() else {
                eprintln!("usage: primecortex plugins remove <name>");
                std::process::exit(2);
            };
            let removed = primecortex_orchestrate::PluginStore::remove(&dir, name)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{}",
                if removed {
                    format!("removed plugin `{name}`")
                } else {
                    format!(
                        "plugin `{name}` is not a user-installed directory (built-in plugins can be disabled with `plugins disable {name}`)"
                    )
                }
            );
            Ok(())
        }
        "init" => {
            let p = &flags.common.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex plugins init \"<name>\" \"<desc>\"");
                std::process::exit(2);
            }
            let path = primecortex_orchestrate::PluginStore::init(&dir, &p[0], &p[1..].join(" "))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("created plugin manifest at {}", path.display());
            Ok(())
        }
        other => {
            eprintln!("unknown plugins subcommand: {other}");
            std::process::exit(2);
        }
    }
}
