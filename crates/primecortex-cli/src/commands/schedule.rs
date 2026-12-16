//! `schedule` subcommand (cron job registry + ticker) and `goal`
//! subcommand (durable autonomy goal per session).

use super::*;

/// Earliest `(job id, instant)` candidate (CLI-30): compares
/// `DateTime` values (ties broken by job id for determinism);
/// RFC3339 strings are formatting for display only.
#[must_use]
pub(crate) fn earliest_next_run(
    candidates: Vec<(String, chrono::DateTime<chrono::Utc>)>,
) -> Option<(String, chrono::DateTime<chrono::Utc>)> {
    candidates
        .into_iter()
        .min_by(|a, b| a.1.cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
}

pub(crate) async fn cmd_schedule(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let registry: JobRegistry = open_job_registry(&dir)?;
    let now = chrono::Utc::now();

    match sub {
        "list" => {
            let jobs = registry.list().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            if jobs.is_empty() {
                println!(
                    "no scheduled jobs (persisted in {} — none yet)",
                    dir.join(SCHEDULE_FILE_NAME).display()
                );
                return Ok(());
            }
            for job in &jobs {
                let next = match job.next_run_after(now) {
                    Ok(dt) => dt.to_rfc3339(),
                    Err(_) => "paused-or-never".to_owned(),
                };
                println!(
                    "{}  [{}]  {} ({})  next: {}",
                    job.id,
                    if job.is_paused() { "paused" } else { "active" },
                    job.expression,
                    job.zone,
                    next
                );
            }
            Ok(())
        }
        "next" => {
            let jobs = registry.list().await.map_err(|e| anyhow::anyhow!("{e}"))?;
            // CLI-30: compare instants, not RFC3339 strings (different
            // UTC offsets order wrong lexicographically).
            let mut candidates: Vec<(String, chrono::DateTime<chrono::Utc>)> = Vec::new();
            for job in &jobs {
                if let Ok(dt) = job.next_run_after(now) {
                    candidates.push((job.id.clone(), dt.with_timezone(&chrono::Utc)));
                }
            }
            match earliest_next_run(candidates) {
                Some((id, when)) => println!("next run: {id} at {}", when.to_rfc3339()),
                None => println!("no upcoming runs (no active jobs)"),
            }
            Ok(())
        }
        "add" => {
            // Usage: schedule add "<label>" "<cron>" "<zone>" "<prompt>"
            let p = &flags.common.positional;
            if p.len() < 4 {
                eprintln!(
                    "usage: primecortex schedule add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\""
                );
                std::process::exit(2);
            }
            let job = match registry
                .create(primecortex_orchestrate::NewJob::new(
                    p[0].clone(),
                    p[1].clone(),
                    p[2].clone(),
                    p[3..].join(" "),
                ))
                .await
            {
                Ok(job) => job,
                // Invalid cron/zone is a usage error (exit 2, CLI-24).
                Err(e) => exit_usage(&format!("schedule add: {e}")),
            };
            println!("created {} ({})", job.id, job.expression);
            Ok(())
        }
        "run" => {
            // Foreground ticker: fire due jobs every --interval seconds
            // (default 30) as agent turns, up to --max-concurrent
            // (default 4) in parallel. Deny-by-default approver
            // (gated tools refused) unless --approve-all is given.
            // Run history persists into schedule.json (last_run/status,
            // rotated to the newest 20 runs per job).
            // Catch-up (--catch-up skip|once|catch-up, default once):
            // slots missed while the ticker was down fire once for the
            // whole stretch instead of bursting or vanishing.
            let interval_secs = flags.schedule.interval.unwrap_or(30);
            if interval_secs == 0 {
                eprintln!("schedule run: --interval must be >= 1 second");
                std::process::exit(2);
            }
            let catch_up = match flags.schedule.catch_up.as_deref() {
                Some(text) => match primecortex_orchestrate::CatchUpPolicy::parse(text) {
                    Ok(policy) => policy,
                    Err(e) => exit_usage(&format!("--catch-up: {e}")),
                },
                None => primecortex_orchestrate::CatchUpPolicy::FireOnce,
            };
            let (ticker_tools, _ticker_mcp) = registry_with_mcp(&dir).await?;
            // Heartbeat (--heartbeat SECONDS): wake prompt fired by
            // the ticker on its interval (first tick immediately).
            let heartbeat = flags.schedule.heartbeat.map(|secs| {
                Heartbeat::new(
                    "cli-heartbeat",
                    "Heartbeat: review open goals and recent failures, then continue autonomously.",
                    std::time::Duration::from_secs(secs.max(1)),
                )
            });
            let sched_sessions = open_session_store(&dir)?;
            // Durable ticker cursor handle (second db handle on the
            // same schedule.cdb; the registry's own handle writes
            // jobs/runs, this one only reads/writes previous_tick).
            let tick_store = FileJobStore::load(&dir.join(SCHEDULE_FILE_NAME))?;
            let mut sched_cfg = flags_agent_config(&flags);
            attach_learning(
                &mut sched_cfg,
                &flags,
                &sched_sessions,
                &dir,
                pick_provider_for_review(&flags),
            );
            primecortex_cli::run_schedule_ticker(
                registry,
                primecortex_cli::TickerConfig::new(
                    pick_provider_for_role(&flags, flags_role(&flags))?,
                    ticker_tools,
                    sched_cfg,
                    approver_for(flags.agent.approve_all, flags.agent.deny_gated),
                    cwd(&flags),
                    std::time::Duration::from_secs(interval_secs),
                )
                .with_concurrency(flags.schedule.max_concurrent)
                .with_catch_up(catch_up)
                .with_heartbeat(heartbeat)
                .with_previous_tick_store(tick_store),
            )
            .await?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown schedule subcommand: {other}\nusage: primecortex schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--approve-all|--deny-gated] (foreground ticker; due jobs fire as agent turns, history persists in schedule.json; Ctrl-C stops)"
            );
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------
// goal / wave / rollback commands
// ---------------------------------------------------------------------------

/// `primecortex goal "<text>" [--session ID]` — start a goal turn:
/// persists the goal durably in the session row and runs one turn
/// with a goal system-prompt prefix. `goal show [--session ID]` /
/// `goal clear [--session ID]` read/remove it. Without `--session`
/// the most recently updated session is used; with none existing,
/// `goal "<text>"` creates a fresh session and `show`/`clear`
/// honestly report "no goal".
pub(crate) async fn cmd_goal(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    // `goal "<text>"` (no subcommand word) is the start form.
    let (action, text_args): (&str, Vec<String>) = match sub {
        "show" | "clear" => (sub, rest.to_vec()),
        _ => ("start", args.to_vec()),
    };
    let flags = parse_flags(&text_args)?;
    // CLI-11: a present-but-unparseable session id (`--session` or
    // the show/clear positional) is a usage error (exit 2) — never a
    // fall-through to the most-recent session (`goal clear bogus`
    // must not clear the wrong session's goal).
    if let Some(id_text) = &flags.cmd.session
        && id_text.parse::<SessionId>().is_err()
    {
        exit_usage(&format!("goal: invalid session id: {id_text}"));
    }
    if action != "start"
        && let Some(id_text) = flags.common.positional.first()
        && id_text.parse::<SessionId>().is_err()
    {
        exit_usage(&format!("goal: invalid session id: {id_text}"));
    }
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let cwd = cwd(&flags);

    let resolve_session = |store: &SessionStore| -> anyhow::Result<Option<Session>> {
        if let Some(id_text) = &flags.cmd.session {
            let id = parse_session_id(id_text)?;
            let (session, _) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(Some(session));
        }
        if let Some(id_text) = flags.common.positional.first()
            && action != "start"
            && let Ok(id) = id_text.parse::<SessionId>()
        {
            let (session, _) = store.load(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            return Ok(Some(session));
        }
        Ok(store
            .list()
            .map_err(|e| anyhow::anyhow!("{e}"))?
            .into_iter()
            .next())
    };

    match action {
        "show" => {
            match resolve_session(&store)? {
                Some(session) => match &session.goal {
                    Some(goal) => println!("goal {}: {goal}", session.id),
                    None => println!("no goal set for session {}", session.id),
                },
                None => println!("no sessions yet (no goal to show)"),
            }
            Ok(())
        }
        "clear" => {
            match resolve_session(&store)? {
                Some(session) => {
                    store
                        .set_goal(session.id, None)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    println!("goal cleared for session {}", session.id);
                }
                None => println!("no sessions yet (nothing to clear)"),
            }
            Ok(())
        }
        _ => {
            // start: goal text is the positional remainder (flags were
            // already extracted by parse_flags).
            if action == "start" && flags.common.positional.is_empty() {
                eprintln!(
                    "usage: primecortex goal \"<text>\" [--session ID] | goal show [--session ID] | goal clear [--session ID]"
                );
                std::process::exit(2);
            }
            let goal_text = flags.common.positional.join(" ");
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            let (mut session, mut history) = match resolve_session(&store)? {
                Some(existing) => {
                    let (_, h) = store
                        .load(existing.id)
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                    (existing, h)
                }
                None => (new_session(&provider, &cwd), Vec::new()),
            };
            session.goal = Some(goal_text.clone());
            store
                .save(&session, &history)
                .map_err(|e| anyhow::anyhow!("persist goal: {e}"))?;
            let mut cfg = flags_agent_config(&flags);
            attach_learning(
                &mut cfg,
                &flags,
                &store,
                &dir,
                pick_provider_for_review(&flags),
            );
            cfg.system = format!(
                "Goal (durable autonomy target): {goal_text}\n\n{}",
                cfg.system
            );
            let sink: Arc<dyn SessionSink> = Arc::new(PersistingSink {
                store: Arc::clone(&store),
                session: session.clone(),
            });
            let agent = Agent::new(provider, tools, cfg)
                .with_sink(sink)
                .with_approver(approver_for(
                    flags.agent.approve_all,
                    flags.agent.deny_gated,
                ))
                // Code Mode gate (A3): attached after the approver so
                // inner codemode.execute calls run through it.
                .with_codemode_gate(session.id.to_string());
            let ctx = ToolContext {
                cwd: cwd.clone(),
                session_id: session.id.to_string(),
            };
            match agent.run_turn(&mut history, goal_text.clone(), &ctx).await {
                Ok(out) => {
                    print_turn(&out);
                    println!("goal: {goal_text}");
                    println!("session: {}", session.id);
                    Ok(())
                }
                Err(e) => {
                    eprintln!("error: {e}");
                    std::process::exit(1);
                }
            }
        }
    }
}

#[cfg(test)]
mod schedule_next_tests {
    use super::earliest_next_run;

    /// CLI-30: `09:00+01:00` (08:00Z) beats `08:30Z` as an instant,
    /// even though the RFC3339 strings compare the other way.
    #[test]
    fn earliest_next_run_compares_instants_not_strings() {
        let plus_one: chrono::DateTime<chrono::Utc> =
            chrono::DateTime::parse_from_rfc3339("2026-01-01T09:00:00+01:00")
                .expect("parse")
                .with_timezone(&chrono::Utc);
        let zulu: chrono::DateTime<chrono::Utc> =
            chrono::DateTime::parse_from_rfc3339("2026-01-01T08:30:00Z")
                .expect("parse")
                .with_timezone(&chrono::Utc);
        assert!(plus_one < zulu);
        let best = earliest_next_run(vec![
            ("job-zulu".to_owned(), zulu),
            ("job-plus-one".to_owned(), plus_one),
        ])
        .expect("a next run");
        assert_eq!(best.0, "job-plus-one");
        assert!(earliest_next_run(Vec::new()).is_none());
    }
}
