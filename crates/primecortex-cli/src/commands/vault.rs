//! `vault`, `a2a`, and `audit` subcommands.

use super::*;

pub(crate) fn cmd_vault(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    let rest = if args.is_empty() { args } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let vault_dir = std::env::var("PRIMECORTEX_VAULT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| dir.join("vault"));
    let db =
        primecortex_vault::RustVaultDb::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    let vcs = primecortex_vault::VaultVcs::open(&vault_dir).map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "status" => {
            println!("vault:   {}", vault_dir.display());
            println!("docs:    {}", db.doc_count());
            println!("edges:   {}", db.edge_count());
            println!(
                "head:    {}",
                vcs.head().unwrap_or_else(|| "(empty)".into())
            );
        }
        "search" => {
            let q = rest.join(" ");
            let hits = db.search(&q, None, 15);
            for (i, h) in hits.iter().enumerate() {
                println!(
                    "{}. [{}] {} (score {:.2})",
                    i + 1,
                    h.doc.category,
                    h.doc.key,
                    h.score
                );
            }
        }
        "log" => {
            for c in vcs.log(20) {
                println!(
                    "{} {} ({}) — {}",
                    // FIXED (T50): was `&c.sha[..12.min(len)]` (hex is
                    // ASCII, but keep the cut boundary-safe).
                    primecortex_types::text::truncate_bytes(&c.sha, 12),
                    c.author,
                    c.timestamp,
                    c.message
                );
            }
        }
        "sync" => {
            let report = vcs
                .sync_with_git_remote("primecortex cli vault sync")
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "synced: pulled={} pushed={} branch={} ({})",
                report.pulled, report.pushed, report.branch, report.detail
            );
        }
        other => exit_usage(&format!(
            "unknown vault subcommand {other:?} (status|search|log|sync)"
        )),
    }
    Ok(())
}

pub(crate) async fn cmd_a2a(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("card");
    match sub {
        "card" => {
            let base = args
                .get(1)
                .cloned()
                .unwrap_or_else(|| "http://127.0.0.1:8765".to_owned());
            let card = primecortex_a2a::AgentCard::primecortex_default(&base);
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        "discover" => {
            let Some(url) = args.get(1) else {
                exit_usage("usage: primecortex a2a discover <base-url>");
            };
            let card = primecortex_a2a::discover_agent(url)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&card)?);
        }
        other => exit_usage(&format!("unknown a2a subcommand {other:?} (card|discover)")),
    }
    Ok(())
}

pub(crate) fn cmd_audit(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    if let Some(id_str) = &flags.cmd.otel {
        let id: SessionId = id_str
            .trim()
            .parse()
            .map_err(|e| anyhow::anyhow!("invalid session id `{id_str}`: {e}"))?;
        let otel = store
            .export_otel_json(id)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        println!("{}", serde_json::to_string_pretty(&otel)?);
        return Ok(());
    }
    let days = flags.cmd.days.unwrap_or(90).clamp(1, 365);
    let limit = flags.cmd.limit.unwrap_or(100);
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let rows = store
        .query_action_audit(since, limit)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    if rows.is_empty() {
        println!("no recorded actions in the last {days} days");
    } else {
        for r in rows {
            println!(
                "{}  [{}]  {}  {}  session={}  {}",
                r.created_at, r.kind, r.tool, r.status, r.session_id, r.detail
            );
        }
    }
    Ok(())
}
