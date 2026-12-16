//! `sessions` subcommand: list/show/resume/export/grep/ledger/replay.

use super::*;

pub(crate) fn parse_session_id(text: &str) -> anyhow::Result<SessionId> {
    text.parse::<SessionId>()
        .map_err(|_| anyhow::anyhow!("invalid session id: {text}"))
}

/// Optional positional session id (CLI-11): `None` when absent, an
/// error naming the bad id when present-but-unparseable — never a
/// silent fall-through to a fresh/most-recent session.
pub(crate) fn parse_optional_session_id(text: Option<&str>) -> anyhow::Result<Option<SessionId>> {
    match text {
        None => Ok(None),
        Some(t) => Ok(Some(parse_session_id(t)?)),
    }
}

/// First positional as a session id for `repl`/`tui`/`goal`
/// (CLI-11): absent → `None`; present-but-unparseable → usage error
/// exit 2 naming the bad id.
pub(crate) fn positional_session_id_or_usage(flags: &Flags, command: &str) -> Option<SessionId> {
    match parse_optional_session_id(flags.common.positional.first().map(String::as_str)) {
        Ok(id) => id,
        Err(e) => exit_usage(&format!(
            "{command}: {e} (pass a session id from `sessions list`, or no positional argument)"
        )),
    }
}

/// Required session-id positional for `sessions <sub> <id>` (CLI-24):
/// missing or unparseable → usage error exit 2 (one convention for
/// every argument error).
pub(crate) fn required_session_id(flags: &Flags, usage: &str) -> SessionId {
    let Some(text) = flags.common.positional.first() else {
        exit_usage(usage);
    };
    match parse_session_id(text) {
        Ok(id) => id,
        Err(e) => exit_usage(&e.to_string()),
    }
}

pub(crate) fn fmt_ts(ts: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(ts, 0).map_or_else(
        || ts.to_string(),
        |d| d.format("%Y-%m-%d %H:%M:%S").to_string(),
    )
}

/// One tool-effect ledger row as a single greppable line (shared by
/// `sessions ledger` and the ledger section of `sessions replay`).
pub(crate) fn print_ledger_entry(entry: &primecortex_core::session_store::LedgerEntry) {
    println!(
        "#{} turn={} {} {} key={} args_hash={} result_hash={} hash={} prev_hash={} at={}",
        entry.seq,
        entry.turn_index,
        entry.tool,
        entry.status,
        entry.effect_key,
        entry.args_hash,
        entry.result_hash.as_deref().unwrap_or("-"),
        entry.hash,
        entry.prev_hash,
        fmt_ts(entry.created_at)
    );
}

pub(crate) fn cmd_sessions(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `--max-depth N` is sessions-local (`sessions tree`); the shared
    // flag parser has no such option, so extract it here before
    // delegating the remaining flags to `parse_flags`. Likewise
    // `sessions grep --role <msg-role>`: the shared parser validates
    // `--role` as a *routing* role (planner|worker|…), so the
    // message-role filter is extracted here for the grep subcommand
    // only and never reaches the shared parser.
    let mut max_depth: Option<usize> = None;
    let mut grep_role: Option<String> = None;
    let mut with_ledger = false;
    let mut rest_owned: Vec<String> = Vec::with_capacity(rest.len());
    let mut rest_iter = rest.iter().peekable();
    while let Some(arg) = rest_iter.next() {
        if arg == "--max-depth" {
            let Some(value) = rest_iter.next() else {
                exit_usage("usage: sessions tree [--max-depth N]");
            };
            max_depth = Some(value.parse().unwrap_or_else(|_| {
                exit_usage(&format!("--max-depth expects a number, got {value:?}"))
            }));
        } else if let Some(value) = arg.strip_prefix("--max-depth=") {
            max_depth = Some(value.parse().unwrap_or_else(|_| {
                exit_usage(&format!("--max-depth expects a number, got {value:?}"))
            }));
        } else if sub == "grep" && arg == "--role" {
            let Some(role_value) = rest_iter.next() else {
                exit_usage("usage: sessions grep \"<query>\" [--role user|assistant|system|tool]");
            };
            grep_role = Some(role_value.clone());
        } else if sub == "grep"
            && let Some(value) = arg.strip_prefix("--role=")
        {
            grep_role = Some(value.to_owned());
        } else if sub == "purge" && arg == "--with-ledger" {
            with_ledger = true;
        } else {
            rest_owned.push(arg.clone());
        }
    }
    let flags = parse_flags(&rest_owned)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;

    match sub {
        "list" => {
            let sessions = store.list().map_err(|e| anyhow::anyhow!("{e}"))?;
            if sessions.is_empty() {
                println!("no sessions yet (data: {})", dir.display());
                return Ok(());
            }
            for s in &sessions {
                println!(
                    "{}  {}  {}  {}  {}",
                    s.id,
                    fmt_ts(s.updated_at),
                    s.provider,
                    s.model,
                    s.title.as_deref().unwrap_or("(untitled)")
                );
            }
            Ok(())
        }
        "show" => {
            let id = required_session_id(&flags, "usage: sessions show <id>");
            let (session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("id:       {}", session.id);
            println!(
                "title:    {}",
                session.title.as_deref().unwrap_or("(untitled)")
            );
            println!("state:    {}", session.state.label());
            println!("provider: {}", session.provider);
            println!("model:    {}", session.model);
            println!("cwd:      {}", session.cwd);
            println!("created:  {}", fmt_ts(session.created_at));
            println!("updated:  {}", fmt_ts(session.updated_at));
            println!("messages: {}", messages.len());
            for (i, m) in messages.iter().enumerate() {
                println!(
                    "[{i}] {}: {}",
                    primecortex_cli::role_label(m.role),
                    m.plain_text().replace('\n', " ")
                );
            }
            Ok(())
        }
        "delete" => {
            let id = required_session_id(&flags, "usage: sessions delete <id>");
            store.delete(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("deleted {id}");
            Ok(())
        }
        "purge" => {
            let id = required_session_id(&flags, "usage: sessions purge <id> --with-ledger");
            super::sessions_purge::cmd_sessions_purge(&store, id, with_ledger)
        }
        "fork" => {
            let id = required_session_id(&flags, "usage: sessions fork <id> [--at N]");
            let (child, copied) = store
                .fork(id, flags.cmd.at)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("forked {id} -> {} ({} messages)", child.id, copied.len());
            Ok(())
        }
        "export" => {
            let id = required_session_id(
                &flags,
                "usage: sessions export <id> [--format md|jsonl|transcript-json]",
            );
            let fmt = flags.common.format.as_deref().unwrap_or("md");
            let (session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let text = match fmt {
                "md" | "markdown" => render_markdown(&session, &messages),
                "jsonl" => render_jsonl(&session, &messages),
                "transcript-json" | "json" => render_transcript_json(&session, &messages),
                other => {
                    eprintln!("unknown export format: {other} (expected md|jsonl|transcript-json)");
                    std::process::exit(2);
                }
            };
            print!("{text}");
            if !text.ends_with('\n') {
                println!();
            }
            Ok(())
        }
        "grep" => {
            let query = flags.common.positional.join(" ");
            if query.trim().is_empty() {
                eprintln!(
                    "usage: sessions grep \"<query>\" [--limit N] [--role user|assistant|system|tool]"
                );
                std::process::exit(2);
            }
            // `--role` here filters message roles (extracted in the
            // `cmd_sessions` pre-scan; see there for why it must not
            // go through the shared parser's routing-role slot).
            let role_filter: Option<Vec<primecortex_types::Role>> = match grep_role.as_deref() {
                None => None,
                Some(r) => {
                    let role = match r.to_ascii_lowercase().as_str() {
                        "system" => primecortex_types::Role::System,
                        "user" => primecortex_types::Role::User,
                        "assistant" => primecortex_types::Role::Assistant,
                        "tool" => primecortex_types::Role::Tool,
                        other => exit_usage(&format!(
                            "unknown --role {other:?} (expected user|assistant|system|tool)"
                        )),
                    };
                    Some(vec![role])
                }
            };
            let limit = flags.cmd.limit.unwrap_or(50);
            // FTS5 first (BM25-ranked, `[…]`-highlighted snippets). The
            // substring scan below is only a fallback for when FTS
            // yields nothing (empty FTS table / no FTS hits, e.g.
            // punctuation-only queries) — never the primary path.
            let fts_hits = store
                .search_messages(&query, limit, role_filter.as_deref())
                .unwrap_or_default();
            if !fts_hits.is_empty() {
                for hit in &fts_hits {
                    println!(
                        "{} [{}] {}: {}",
                        hit.session_id,
                        hit.message_id,
                        primecortex_cli::role_label(hit.role),
                        hit.snippet
                    );
                }
                return Ok(());
            }
            let hits = grep_sessions(&store, &query)?;
            let hits: Vec<_> = hits
                .into_iter()
                .filter(|h| {
                    role_filter.as_ref().is_none_or(|roles| {
                        roles
                            .iter()
                            .any(|r| primecortex_cli::role_label(*r) == h.role)
                    })
                })
                .take(limit)
                .collect();
            if hits.is_empty() {
                println!("no matches for {query:?}");
                return Ok(());
            }
            for hit in &hits {
                println!(
                    "{} [{}] {}: {}",
                    hit.session_id, hit.index, hit.role, hit.snippet
                );
            }
            Ok(())
        }
        "tree" => {
            let entries = store
                .list_with_parent()
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("no sessions yet (data: {})", dir.display());
                return Ok(());
            }
            use std::collections::{HashMap, HashSet};
            let known: HashSet<SessionId> = entries.iter().map(|(s, _)| s.id).collect();
            let mut children: HashMap<SessionId, Vec<usize>> = HashMap::new();
            let mut roots: Vec<usize> = Vec::new();
            for (i, (_, parent)) in entries.iter().enumerate() {
                match parent {
                    // Self-parented rows and dangling parent ids are
                    // treated as roots (honest tree, no fake nesting).
                    Some(p) if known.contains(p) && *p != entries[i].0.id => {
                        children.entry(*p).or_default().push(i);
                    }
                    _ => roots.push(i),
                }
            }
            // Iterative DFS (roots, then children, newest first as
            // listed); `visited` guards against parent cycles.
            let mut visited: HashSet<SessionId> = HashSet::new();
            let mut stack: Vec<(usize, usize)> = roots.iter().rev().map(|&i| (i, 0)).collect();
            while let Some((idx, depth)) = stack.pop() {
                let (session, _) = &entries[idx];
                if !visited.insert(session.id) {
                    continue;
                }
                println!(
                    "{}{}  {}  {}  {}",
                    "  ".repeat(depth),
                    session.id,
                    session.state.label(),
                    fmt_ts(session.updated_at),
                    session.title.as_deref().unwrap_or("(untitled)"),
                );
                if max_depth.is_some_and(|max| depth >= max) {
                    continue;
                }
                if let Some(kids) = children.get(&session.id) {
                    for &k in kids.iter().rev() {
                        stack.push((k, depth + 1));
                    }
                }
            }
            Ok(())
        }
        "ledger" => {
            let id = required_session_id(&flags, "usage: sessions ledger <id> [--limit N]");
            // Load first so an unknown session is a loud NotFound,
            // not an empty-looking ledger.
            store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let limit = flags.cmd.limit.unwrap_or(200);
            let entries = store
                .ledger_entries(id, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("no tool-effect ledger entries for {id}");
                return Ok(());
            }
            for entry in &entries {
                print_ledger_entry(entry);
            }
            Ok(())
        }
        "verify" => {
            let id = required_session_id(&flags, "usage: sessions verify <id>");
            let report = store
                .ledger_verify(id)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match report.broken_seq {
                Some(seq) => println!(
                    "ledger chain BROKEN at seq {seq}: {} entries checked, {} pending",
                    report.checked,
                    report.pending_seqs.len()
                ),
                None => println!(
                    "ledger chain ok: {} entries checked, {} pending",
                    report.checked,
                    report.pending_seqs.len()
                ),
            }
            if !report.pending_seqs.is_empty() {
                let entries = store
                    .ledger_entries(id, 100_000)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                for entry in entries.iter().filter(|e| e.status == "pending") {
                    println!(
                        "pending (crash suspect — effect outcome unknown): seq {} key={} tool={} turn={}",
                        entry.seq, entry.effect_key, entry.tool, entry.turn_index
                    );
                }
            }
            // Scriptable verdict: exit 1 on a broken chain OR any
            // pending (unfinalized) effect; 0 only when fully clean.
            if !report.chain_ok || !report.pending_seqs.is_empty() {
                std::process::exit(1);
            }
            Ok(())
        }
        "replay" => {
            let id = required_session_id(&flags, "usage: sessions replay <id> [--limit N]");
            let (_session, messages) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let limit = flags.cmd.limit.unwrap_or(1000);
            let entries = store
                .ledger_entries(id, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            // Dry inspection only: replay prints what was recorded,
            // in recorded order — logged tool effects are NEVER
            // re-executed here.
            println!("replay {id} (dry inspection — tool effects are NOT re-executed)");
            println!(
                "== tool-effect ledger ({} entries, seq order) ==",
                entries.len()
            );
            if entries.is_empty() {
                println!("(no ledger entries)");
            }
            for entry in &entries {
                print_ledger_entry(entry);
            }
            println!("== transcript ({} messages, seq order) ==", messages.len());
            for (i, m) in messages.iter().enumerate() {
                println!(
                    "[{i}] {}: {}",
                    primecortex_cli::role_label(m.role),
                    m.plain_text().replace('\n', " ")
                );
            }
            Ok(())
        }
        "resume" => {
            // Handled by the async repl path in main dispatch; kept here
            // for a clear message when invoked through this fn.
            eprintln!("usage: primecortex sessions resume <id>  (starts the repl on that session)");
            std::process::exit(2);
        }
        other => {
            eprintln!(
                "unknown sessions subcommand: {other}\nusage: primecortex sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|purge <id> --with-ledger|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\" [--limit N] [--role user|assistant|system|tool]|tree [--max-depth N]|ledger <id> [--limit N]|verify <id>|replay <id> [--limit N]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod session_id_parse_tests {
    use super::parse_optional_session_id;
    use primecortex_types::SessionId;

    /// CLI-11: a present-but-unparseable positional is an error
    /// naming the bad id (callers turn it into exit 2), never a
    /// silent fall-through to a fresh/most-recent session.
    #[test]
    fn optional_positional_session_id_rejects_bogus() {
        assert_eq!(parse_optional_session_id(None).expect("absent"), None);
        let err = parse_optional_session_id(Some("bogus-id")).expect_err("bogus must err");
        assert!(err.to_string().contains("bogus-id"), "{err}");
        let good = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            parse_optional_session_id(Some(&good)).expect("good"),
            good.parse::<SessionId>().ok()
        );
    }
}
