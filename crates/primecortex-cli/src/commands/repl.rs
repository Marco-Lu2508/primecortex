//! `repl`/`chat` subcommand: interactive stdin/stdout session loop.

use super::*;

pub(crate) async fn cmd_repl(args: &[String]) -> anyhow::Result<()> {
    // Browser cleanup on command end (normal, error, panic unwind):
    // the guard lives for the WHOLE repl session, so browsers stay
    // open between turns and close only when the command ends.
    let _browser_guard = BrowserCleanupGuard;
    let flags = parse_flags(args)?;
    // CLI-11: a present-but-unparseable positional session id is a
    // usage error (exit 2), never a silent fresh session.
    let resume_id = positional_session_id_or_usage(&flags, "repl");
    let profile = profile_or_exit2(&flags);
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let cwd = cwd(&flags);

    // Optional resume target: first positional may be a session id
    // (validated above — present-but-unparseable already exited 2).
    let mut session = new_session(&provider, &cwd);
    let mut history: Vec<Message> = Vec::new();
    if let Some(id) = resume_id {
        match store.resume(id) {
            Ok((loaded, restored)) => {
                session = loaded;
                history = restored;
                println!(
                    "resumed session {} ({} messages)",
                    session.id,
                    history.len()
                );
            }
            Err(e) => {
                eprintln!("error: could not resume {id}: {e}");
                std::process::exit(1);
            }
        }
    }

    println!(
        "PrimeCortex {} — provider={} model={} reasoning={} session={} data={}",
        env!("CARGO_PKG_VERSION"),
        provider.slug(),
        provider.default_model(),
        flags_agent_config(&flags).reasoning_effort,
        session.id,
        dir.display()
    );
    println!("Type a prompt and press Enter. Empty line or Ctrl-C exits.");
    let auto_budget = flags
        .agent
        .autonomous
        .then(|| flags_autonomous_budget(&flags));
    if auto_budget.is_some() {
        println!(
            "[autonomous budgets: turns={} tokens={} seconds={} — limits, not success]",
            flags
                .agent
                .max_turns
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
            flags
                .agent
                .max_tokens
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
            flags
                .agent
                .max_seconds
                .map_or_else(|| "unbounded".to_owned(), |v| v.to_string()),
        );
    }

    // `_mcp` owns the MCP connections: it must stay alive for the
    // whole repl session (dropping it closes the servers).
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let agent = build_agent(provider.clone(), tools, &flags, &store, &session);
    let ctx = ToolContext {
        cwd,
        session_id: session.id.to_string(),
    };
    let mut line = String::new();
    let mut auto_turns = 0usize;
    let mut auto_tokens: u64 = 0;
    let auto_start = std::time::Instant::now();
    loop {
        line.clear();
        print!("> ");
        use std::io::Write;
        std::io::stdout().flush().ok();
        if std::io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let text = line.trim();
        if text.is_empty() {
            break;
        }
        // Bounded autonomous budgets (checked BEFORE the turn; a stop
        // here is a LIMIT report, never a success claim).
        if let Some(budget) = &auto_budget {
            if let Some(max) = budget.max_turns
                && auto_turns >= max
            {
                println!(
                    "[autonomous: turn budget {} exhausted — repl stopped (a limit, not a result)]",
                    max
                );
                break;
            }
            if let Some(max) = budget.max_tokens
                && auto_tokens >= max
            {
                println!(
                    "[autonomous: token budget {} exhausted at {} reported tokens — repl stopped (a limit, not a result)]",
                    max, auto_tokens
                );
                break;
            }
            if let Some(max) = budget.max_duration
                && auto_start.elapsed() >= max
            {
                println!(
                    "[autonomous: time budget {}s exhausted — repl stopped (a limit, not a result)]",
                    max.as_secs()
                );
                break;
            }
        }
        match agent.run_turn(&mut history, text.to_owned(), &ctx).await {
            Ok(out) => {
                auto_turns += 1;
                auto_tokens = auto_tokens.saturating_add(out.usage.total());
                print_turn(&out);
            }
            Err(e) => eprintln!("error: {e}"),
        }
    }
    if auto_budget.is_some() {
        println!(
            "[autonomous: session ended after {auto_turns} turn(s), {auto_tokens} reported tokens (budgets are limits; use --gate-cmd with `run` for success evidence)]"
        );
    }
    Ok(())
}
