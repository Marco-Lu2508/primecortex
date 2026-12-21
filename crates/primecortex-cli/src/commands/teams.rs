//! Collaboration subcommands: `team`/`team-sync`, `inbox`,
//! `connectors`, `teams`, and `routines`.

use super::*;

pub(crate) async fn cmd_team_sync(args: &[String]) -> anyhow::Result<()> {
    // `--topic`/`--tags`/`--author`/`--hub`/`--token`/`--peers` are
    // team-sync-local (scanned from the raw args below); peel them
    // so the strict shared parser never sees them.
    let parser_args = peel_local_flags(
        args,
        &["topic", "tags", "author", "hub", "token", "peers"],
        &[],
    );
    let flags = parse_flags(&parser_args)?;
    let dir = data_dir(&flags);
    let vault = primecortex_vault::SharedVault::open(dir.join("vault"), "local").ok();
    let store = primecortex_vault::TeamSyncStore::open(&dir, vault)
        .map_err(|e| anyhow::anyhow!("open team sync store: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            let st = store.status();
            println!(
                "Node:       {}\nAuthor:     {}\nHub URL:    {}\nPeers:      {}\nAuto-Sync:  {}\nEntries:    {}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)"),
                if st.peers.is_empty() {
                    "(none)".to_owned()
                } else {
                    st.peers.join(", ")
                },
                st.auto_sync,
                st.entry_count,
            );
        }
        "share" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex team share \"<title>\" \"<body>\" [--topic <topic>] [--tags a,b]"
                );
            }
            let topic = args
                .windows(2)
                .find(|w| w[0] == "--topic")
                .map(|w| w[1].as_str())
                .unwrap_or("infra");
            let tags: Vec<String> = args
                .windows(2)
                .find(|w| w[0] == "--tags")
                .map(|w| {
                    w[1].split(',')
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let entry = store
                .publish_local(title, topic, body, tags, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let report = store.sync_with_peers().await;
            println!(
                "Shared team knowledge '{}' (id={}, pushed={}, pulled={})",
                entry.title, entry.id, report.pushed, report.pulled
            );
        }
        "recall" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .unwrap_or("");
            let entries = store.search(q, None, 20);
            if entries.is_empty() {
                println!("No team knowledge entries found.");
            } else {
                for e in entries {
                    println!(
                        "- [{}] {} (by {} @ {})\n  {}",
                        e.topic, e.title, e.author, e.node_id, e.body
                    );
                }
            }
        }
        "sync" => {
            let report = store.sync_with_peers().await;
            println!(
                "Synced with {} target(s): pushed={}, pulled={}, errors={}",
                report.synced_targets.len(),
                report.pushed,
                report.pulled,
                report.errors.len()
            );
            for err in report.errors {
                eprintln!("  warn: {err}");
            }
        }
        "config" => {
            let author = args
                .windows(2)
                .find(|w| w[0] == "--author")
                .map(|w| w[1].clone());
            let hub = args
                .windows(2)
                .find(|w| w[0] == "--hub")
                .map(|w| w[1].clone());
            let token = args
                .windows(2)
                .find(|w| w[0] == "--token")
                .map(|w| w[1].clone());
            let peers = args.windows(2).find(|w| w[0] == "--peers").map(|w| {
                w[1].split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect()
            });
            let st = store
                .update_config(author, None, hub, peers, token, Some(true))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Updated team sync config: node={}, author={}, hub={}",
                st.node_id,
                st.author,
                st.hub_url.as_deref().unwrap_or("(none)")
            );
        }
        other => {
            anyhow::bail!(
                "unknown team subcommand '{other}'. Try: status | share | recall | sync | config"
            );
        }
    }
    Ok(())
}

pub(crate) fn cmd_inbox(args: &[String]) -> anyhow::Result<()> {
    // `--priority` is inbox-local (scanned from the raw args in the
    // `push` arm); peel it for the strict shared parser.
    let parser_args = peel_local_flags(args, &["priority"], &[]);
    let flags = parse_flags(&parser_args)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::InboxStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open inbox: {e}"))?;
    let sub = args.first().map(String::as_str).unwrap_or("list");
    match sub {
        "list" => {
            let msgs = store.list(false);
            println!("Unread: {} / Total: {}", store.unread_count(), msgs.len());
            for m in msgs.into_iter().take(25) {
                let mark = if m.read { " " } else { "*" };
                println!(
                    "{mark} [{}|{}] {} — {}",
                    m.priority, m.source, m.title, m.body
                );
            }
        }
        "push" => {
            let pos: Vec<&str> = args[1..]
                .iter()
                .filter(|a| !a.starts_with("--"))
                .map(String::as_str)
                .collect();
            let title = pos.first().copied().unwrap_or("");
            let body = pos.get(1).copied().unwrap_or("");
            if title.is_empty() || body.is_empty() {
                anyhow::bail!(
                    "usage: primecortex inbox push \"<title>\" \"<body>\" [--priority info|warn|urgent]"
                );
            }
            let prio = args
                .windows(2)
                .find(|w| w[0] == "--priority")
                .map(|w| w[1].as_str())
                .unwrap_or("info");
            let msg = store
                .push(title, body, prio, "cli", None, None)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "Pushed proactive inbox message '{}' (id={})",
                msg.title, msg.id
            );
        }
        "read-all" => {
            let n = store.mark_all_read().map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("Marked {n} inbox message(s) as read.");
        }
        other => anyhow::bail!("unknown inbox subcommand '{other}'. Try: list | push | read-all"),
    }
    Ok(())
}

pub(crate) async fn cmd_connectors(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let catalog = primecortex_tools::NativePluginsConfig::load(&dir).views();
    match sub {
        "list" | "search" => {
            let q = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            let filtered: Vec<_> = catalog
                .into_iter()
                .filter(|p| {
                    q.is_empty()
                        || p.id.to_ascii_lowercase().contains(&q)
                        || p.name.to_ascii_lowercase().contains(&q)
                        || p.category.to_ascii_lowercase().contains(&q)
                })
                .collect();
            println!("Native Plugins ({}):", filtered.len());
            for p in filtered {
                println!(
                    "  {:<22} {:<16} {:<24} {}",
                    p.id, p.category, p.status_label, p.name
                );
            }
        }
        "test" => {
            let id = args
                .get(1)
                .filter(|a| !a.starts_with("--"))
                .ok_or_else(|| anyhow::anyhow!("usage: primecortex connectors test <plugin_id>"))?;
            let res = primecortex_tools::test_enterprise_plugin(&dir, id)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("{}", serde_json::to_string_pretty(&res)?);
        }
        other => {
            anyhow::bail!("unknown connectors subcommand '{other}'. Try: list | search | test")
        }
    }
    Ok(())
}

/// Parse `teams add` member specs (CLI-39): comma-separated
/// `name:prompt` segments, split on the FIRST `:` per segment, with
/// quote-aware comma handling — a prompt may be single- or
/// double-quoted to contain commas/colons (`dev:"write code, then
/// test"` stays one member). Zero-member specs and empty names are
/// errors; an empty team is never saved as valid.
pub(crate) fn parse_member_specs(
    spec: &str,
) -> Result<Vec<primecortex_orchestrate::TeamMember>, String> {
    fn split_segments(spec: &str) -> Vec<String> {
        let mut segments = Vec::new();
        let mut current = String::new();
        let mut quote: Option<char> = None;
        let mut chars = spec.chars().peekable();
        while let Some(c) = chars.next() {
            match quote {
                Some(q) => {
                    current.push(c);
                    if c == '\\' && q == '"' {
                        if let Some(next) = chars.next() {
                            current.push(next);
                        }
                    } else if c == q {
                        quote = None;
                    }
                }
                None if c == ',' => segments.push(std::mem::take(&mut current)),
                None if c == '"' || c == '\'' => {
                    quote = Some(c);
                    current.push(c);
                }
                None => current.push(c),
            }
        }
        segments.push(current);
        segments
    }
    fn unquote(raw: &str) -> String {
        let raw = raw.trim();
        let bytes: Vec<char> = raw.chars().collect();
        if bytes.len() >= 2
            && (bytes[0] == '"' || bytes[0] == '\'')
            && bytes[bytes.len() - 1] == bytes[0]
        {
            let inner: String = bytes[1..bytes.len() - 1].iter().collect();
            if bytes[0] == '"' {
                let mut out = String::new();
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        match chars.next() {
                            Some(next) => out.push(next),
                            None => out.push(c),
                        }
                    } else {
                        out.push(c);
                    }
                }
                out
            } else {
                inner
            }
        } else {
            raw.to_owned()
        }
    }
    let mut members = Vec::new();
    for segment in split_segments(spec) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let (name_raw, prompt_raw) = match segment.split_once(':') {
            Some((n, pr)) => (n, pr),
            None => (segment, ""),
        };
        let name = unquote(name_raw).trim().to_owned();
        if name.is_empty() {
            return Err(format!(
                "member name must not be empty in spec segment {segment:?}"
            ));
        }
        members.push(primecortex_orchestrate::TeamMember {
            role: name.clone(),
            name,
            system_prompt: unquote(prompt_raw).trim().to_owned(),
            model: None,
            read_only: false,
            tool_allowlist: Vec::new(),
            autonomy_tier: primecortex_orchestrate::AutonomyTier::Proactive,
        });
    }
    if members.is_empty() {
        return Err(
            "at least one member is required (quote a prompt containing ',' or ':')".to_owned(),
        );
    }
    Ok(members)
}

pub(crate) async fn cmd_teams(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::TeamStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open teams store: {e}"))?;
    match sub {
        "list" => {
            let teams = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if teams.is_empty() {
                println!("no teams configured (in {})", dir.display());
            } else {
                for t in teams {
                    let members: Vec<&str> = t.members.iter().map(|m| m.name.as_str()).collect();
                    println!("{}  [{}]  {}", t.name, members.join(", "), t.description);
                }
            }
            Ok(())
        }
        "add" => {
            let p = &flags.common.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex teams add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\""
                );
                std::process::exit(2);
            }
            let members = match parse_member_specs(&p[2]) {
                Ok(members) => members,
                Err(message) => exit_usage(&format!(
                    "teams add: {message}\nusage: primecortex teams add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\" (quote a prompt containing ',' or ':')"
                )),
            };
            let saved = store
                .upsert(primecortex_orchestrate::BotTeam {
                    name: p[0].clone(),
                    description: p[1].clone(),
                    members,
                    coordinator_prompt: String::new(),
                    created_at: 0,
                    department: String::new(),
                    resource_mode: primecortex_orchestrate::ResourceMode::CostBased,
                    max_concurrent_slots: None,
                    daily_budget_usd: None,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "saved team {} ({} members)",
                saved.name,
                saved.members.len()
            );
            Ok(())
        }
        "run" => {
            let p = &flags.common.positional;
            if p.len() < 2 {
                eprintln!("usage: primecortex teams run \"<name>\" \"<goal>\"");
                std::process::exit(2);
            }
            let Some(team) = store.get(&p[0]).map_err(|e| anyhow::anyhow!("{e}"))? else {
                anyhow::bail!("unknown team `{}`", p[0]);
            };
            let profile = profile_or_exit2(&flags);
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
            let cfg = flags_agent_config(&flags);
            let out = primecortex_orchestrate::run_team(
                &team,
                &p[1..].join(" "),
                provider,
                tools,
                cfg,
                cwd(&flags),
                tokio_util::sync::CancellationToken::new(),
            )
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
            for m in &out.member_outcomes {
                println!("[{}] ({}): {}", m.label, m.status.kind(), m.summary);
            }
            println!("\n=== Synthesis ===\n{}", out.synthesis);
            Ok(())
        }
        other => {
            eprintln!("unknown teams subcommand: {other}");
            std::process::exit(2);
        }
    }
}

pub(crate) async fn cmd_routines(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = primecortex_orchestrate::RoutineStore::open(&dir)
        .map_err(|e| anyhow::anyhow!("open routines store: {e}"))?;
    match sub {
        "list" => {
            let items = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if items.is_empty() {
                println!("no routines configured");
            } else {
                for r in items {
                    println!(
                        "{}  enabled={}  runs={}  {}",
                        r.id, r.enabled, r.run_count, r.name
                    );
                }
            }
            Ok(())
        }
        "add-webhook" => {
            let p = &flags.common.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-webhook \"<id>\" \"<secret-env>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let secret_env = if p[1].trim().is_empty() || p[1].trim() == "-" {
                None
            } else {
                Some(p[1].trim().to_owned())
            };
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: p[0].clone(),
                    trigger: primecortex_orchestrate::RoutineTrigger::Webhook {
                        secret_env,
                        event: "*".to_owned(),
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.common.cwd.clone(),
                    enabled: true,
                    legacy_signature: false,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved webhook routine {}", saved.id);
            Ok(())
        }
        "add-digest" => {
            let p = &flags.common.positional;
            if p.len() < 3 {
                eprintln!(
                    "usage: primecortex routines add-digest \"<id>\" \"<topic>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let saved = store
                .upsert(primecortex_orchestrate::RoutineSpec {
                    id: p[0].clone(),
                    name: format!("Digest: {}", p[1]),
                    trigger: primecortex_orchestrate::RoutineTrigger::Digest {
                        topic: p[1].clone(),
                        sources: Vec::new(),
                        every_secs: 86_400,
                    },
                    prompt: p[2..].join(" "),
                    cwd: flags.common.cwd.clone(),
                    enabled: true,
                    legacy_signature: false,
                    last_run_at: None,
                    run_count: 0,
                })
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("saved digest routine {}", saved.id);
            Ok(())
        }
        other => {
            eprintln!("unknown routines subcommand: {other}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod member_spec_tests {
    use super::parse_member_specs;

    /// CLI-39: a quoted prompt containing ',' and ':' stays ONE
    /// member (the old split mangled it into extra members), and a
    /// zero-member spec is rejected.
    #[test]
    fn member_specs_quote_aware_and_nonempty() {
        let members = parse_member_specs("dev:\"write code, then test: ship it\",qa:review")
            .expect("two members");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].name, "dev");
        assert_eq!(members[0].system_prompt, "write code, then test: ship it");
        assert_eq!(members[1].name, "qa");
        assert_eq!(members[1].system_prompt, "review");
        // Unquoted colon inside a prompt survives the first-colon split.
        let one = parse_member_specs("dev:ship: it").expect("one member");
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].system_prompt, "ship: it");
        assert!(parse_member_specs("").is_err());
        assert!(parse_member_specs(" , ,").is_err());
        assert!(parse_member_specs(":prompt-without-name").is_err());
    }
}
