//! `daemon` subcommand: detached keep-alive scheduler process.

use super::*;

/// Resolve when a stop signal arrives (Ctrl-C, plus SIGTERM on
/// Unix so service stops also run the cleanup path instead of
/// killing the process mid-turn — F15 residual).
async fn daemon_stop_signal() {
    #[cfg(unix)]
    {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut term) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// `primecortex daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--heartbeat \"id|prompt|seconds\"]`
///
/// - `start`: detach a `daemon run` child (own log + PID file in the
///   data dir, no systemd). `--daemon-heartbeat` specs are appended to the
///   daemon heartbeats file before spawning.
/// - `status`: PID liveness probe + log/heartbeat inventory.
/// - `stop`: SIGTERM (then SIGKILL after grace) to the recorded PID.
/// - `attach`: follow the daemon log until interrupted (Ctrl-C) —
///   log following, not a bidirectional terminal.
/// - `run` (internal): the detached keep-alive loop body.
pub(crate) async fn cmd_daemon(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let paths = primecortex_orchestrate::DaemonPaths::new(dir.clone());
    match sub {
        "start" => {
            // Append operator heartbeats first (validated strictly).
            if !flags.schedule.daemon_heartbeats.is_empty() {
                let mut all = primecortex_orchestrate::load_heartbeats(&paths).unwrap_or_default();
                for spec in &flags.schedule.daemon_heartbeats {
                    let hb = primecortex_orchestrate::parse_heartbeat_spec(spec).ok_or_else(|| {
                        anyhow::anyhow!(
                            "daemon start: bad --daemon-heartbeat {spec:?} (expected \"id|prompt|seconds\")"
                        )
                    })?;
                    all.push(hb);
                }
                primecortex_orchestrate::save_heartbeats(&paths, &all)
                    .map_err(|e| anyhow::anyhow!("daemon start: save heartbeats: {e}"))?;
            }
            let status = primecortex_orchestrate::daemon_status(&paths);
            if status.alive {
                match status.pid {
                    Some(pid) => println!(
                        "daemon already running (pid {}) — stop it first to restart",
                        pid
                    ),
                    None => println!("daemon already running — stop it first to restart"),
                }
                return Ok(());
            }
            let interval = flags.schedule.interval.unwrap_or(5);
            if interval == 0 {
                anyhow::bail!("daemon start: --interval must be >= 1 second");
            }
            let pid = primecortex_orchestrate::spawn_daemon(&paths, interval)
                .map_err(|e| anyhow::anyhow!("daemon start: spawn failed: {e}"))?;
            println!(
                "daemon started (pid {pid}, log {}, pid-file {})",
                paths.log_file().display(),
                paths.pid_file().display()
            );
            Ok(())
        }
        "status" => {
            let st = primecortex_orchestrate::daemon_status(&paths);
            if let Some(pid) = st.pid {
                if st.alive {
                    println!("daemon: running (pid {pid})");
                } else {
                    println!(
                        "daemon: stale pid file (pid {pid} not alive) — run `primecortex daemon stop` to clean up"
                    );
                }
            } else {
                println!(
                    "daemon: not running (no pid file at {})",
                    paths.pid_file().display()
                );
            }
            println!(
                "  log: {} (exists: {})",
                st.log_file.display(),
                st.log_exists
            );
            println!("  heartbeats: {}", st.heartbeats);
            Ok(())
        }
        "stop" => match primecortex_orchestrate::stop_daemon(&paths) {
            Ok(Some(pid)) => {
                println!("daemon stopped (pid {pid})");
                Ok(())
            }
            Ok(None) => {
                println!("daemon: not running (nothing to stop)");
                Ok(())
            }
            Err(e) => anyhow::bail!("daemon stop: {e}"),
        },
        "attach" => {
            let st = primecortex_orchestrate::daemon_status(&paths);
            match st.pid {
                Some(pid) if st.alive => println!(
                    "[daemon attach: pid {pid}, following {}; Ctrl-C detaches]",
                    st.log_file.display()
                ),
                Some(pid) => println!(
                    "[daemon attach: pid {pid} is stale; showing the log tail anyway (Ctrl-C detaches)]"
                ),
                None => println!(
                    "[daemon attach: no daemon pid file; showing the log (Ctrl-C detaches)]"
                ),
            }
            let mut offset: u64 = 0;
            loop {
                let (lines, next) =
                    primecortex_orchestrate::follow_log_once(&paths.log_file(), offset)
                        .map_err(|e| anyhow::anyhow!("daemon attach: read log: {e}"))?;
                offset = next;
                for line in &lines {
                    println!("{line}");
                }
                use std::io::Write;
                std::io::stdout().flush().ok();
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }
        }
        "run" => {
            // Browser cleanup on daemon-loop end (normal, error,
            // panic unwind): browsers opened by heartbeat turns
            // close when the loop stops, not between ticks.
            let _browser_guard = BrowserCleanupGuard;
            let interval_secs = flags.schedule.interval.unwrap_or(5).max(1);
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let (tools, _mcp) = registry_with_mcp(&dir).await?;
            // F15 residual: a stop signal drops the loop future
            // (cancelling any in-flight heartbeat turn) and runs
            // the same browser cleanup as a normal loop end.
            let loop_result = tokio::select! {
                res = primecortex_orchestrate::run_daemon_loop(
                    paths,
                    std::time::Duration::from_secs(interval_secs),
                    provider,
                    tools,
                    agent_config(flags.agent.reasoning.as_deref()),
                    cwd(&flags),
                ) => res,
                _ = daemon_stop_signal() => {
                    eprintln!("primecortex daemon: stop signal received");
                    Ok(())
                }
            };
            // Normal loop end (or stop signal): close explicitly
            // (the guard above sync-closes whatever remains on
            // error/panic paths).
            primecortex_tools::close_all_browser_sessions().await;
            loop_result.map_err(|e| anyhow::anyhow!("daemon run: {e}"))?;
            Ok(())
        }
        other => {
            eprintln!(
                "unknown daemon subcommand: {other}\nusage: primecortex daemon start|status|stop|attach [--data-dir DIR] [--interval SECONDS] [--daemon-heartbeat \"id|prompt|seconds\"]"
            );
            std::process::exit(2);
        }
    }
}
