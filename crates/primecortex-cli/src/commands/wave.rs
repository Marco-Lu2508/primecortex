//! `wave` subcommands: parallel subagent waves (plain and spawned).

use super::*;

/// `primecortex wave "<prompt>" [--agents N]` — run `run_wave_with`
/// for real: N parallel children (default 2) on the same prompt,
/// structured JSON outcomes on stdout. Ctrl-C cancels the wave token
/// (children report `cancelled`).
pub(crate) async fn cmd_wave(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let profile = profile_or_exit2(&flags);
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex wave \"<prompt>\" [--agents N] [--cwd DIR] [--data-dir DIR] [--fake] | wave <label=goal> [...] [--harness]"
        );
        std::process::exit(2);
    }
    // Labelled form (`wave a=<goal> b=<goal>`, sandbox/messaging path) is
    // selected by `--harness` or by every positional being a non-empty
    // `label=goal` spec; otherwise the one-prompt/`--agents N` form runs.
    let labelled = !flags.positional.is_empty()
        && flags.positional.iter().all(|spec| {
            spec.split_once('=')
                .is_some_and(|(label, goal)| !label.trim().is_empty() && !goal.trim().is_empty())
        });
    if flags.harness || (labelled && flags.agents.is_none()) {
        return cmd_wave_spawned(args).await;
    }
    let prompt = flags.positional.join(" ");
    let agents = flags.agents.unwrap_or(2).clamp(1, 64);
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let cwd = cwd(&flags);
    let mut cfg = flags_agent_config(&flags);
    if let Ok(wave_sessions) = open_session_store(&dir) {
        attach_learning(
            &mut cfg,
            &flags,
            &wave_sessions,
            &dir,
            pick_provider_for_review(&flags),
        );
    }
    let tasks: Vec<ChildTask> = (1..=agents)
        .map(|n| ChildTask {
            label: format!("child-{n}"),
            goal: prompt.clone(),
            isolation: primecortex_orchestrate::IsolationMode::Shared,
        })
        .collect();
    let cancel = tokio_util::sync::CancellationToken::new();
    let cancel_for_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        cancel_for_signal.cancel();
    });
    let outcomes = run_wave_with(
        provider,
        tools,
        cfg,
        cwd,
        tasks,
        cancel,
        WaveConfig::unbounded(),
    )
    .await;
    signal_task.abort();
    let summary = serde_json::json!({
        "prompt": prompt,
        "agents": agents,
        "outcomes": outcomes.iter().map(|o| serde_json::json!({
            "label": o.label,
            "status": o.status.kind(),
            "summary": o.summary,
            "ok": o.ok(),
        })).collect::<Vec<_>>(),
        "completed": outcomes.iter().filter(|o| o.ok()).count(),
        "failed": outcomes.iter().filter(|o| !o.ok()).count(),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&summary).map_err(|e| anyhow::anyhow!("{e}"))?
    );
    Ok(())
}

/// `primecortex wave <label=goal> [<label=goal> …] [--fake] [--data-dir DIR]`
///
/// Runs the child goals concurrently on the spawned-wave path (message
/// bus attached) and prints one outcome line per child plus the bus
/// transcript. Steering from the CLI is available to library callers
/// via `WaveHandle::steer`; the CLI shows the bus log so sibling/parent
/// messages are visible, never hidden.
pub(crate) async fn cmd_wave_spawned(args: &[String]) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let profile = profile_or_exit2(&flags);
    if flags.positional.is_empty() {
        eprintln!(
            "usage: primecortex wave <label=goal> [<label=goal> …] [--fake] [--data-dir DIR] [--cwd DIR]"
        );
        std::process::exit(2);
    }
    let mut tasks = Vec::new();
    for (i, spec) in flags.positional.iter().enumerate() {
        match spec.split_once('=') {
            Some((label, goal)) if !label.trim().is_empty() && !goal.trim().is_empty() => {
                tasks.push(primecortex_orchestrate::ChildTask {
                    label: label.trim().to_owned(),
                    goal: goal.trim().to_owned(),
                    isolation: primecortex_orchestrate::IsolationMode::Shared,
                });
            }
            _ => {
                eprintln!(
                    "wave: argument {spec:?} is not <label=goal> (position {})",
                    i + 1
                );
                std::process::exit(2);
            }
        }
    }
    let dir = data_dir(&flags);
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    let (tools, _mcp) = registry_with_mcp_for(&dir, profile).await?;
    let bus = primecortex_orchestrate::MessageBus::new();
    let mut cfg = flags_agent_config(&flags);
    if let Ok(wave_sessions) = open_session_store(&dir) {
        attach_learning(
            &mut cfg,
            &flags,
            &wave_sessions,
            &dir,
            pick_provider_for_review(&flags),
        );
    }
    let handle = primecortex_orchestrate::run_wave_spawned(
        provider,
        tools,
        cfg,
        cwd(&flags),
        tasks,
        tokio_util::sync::CancellationToken::new(),
        primecortex_orchestrate::WaveConfig::unbounded(),
        bus.clone(),
    );
    println!(
        "wave: {} child(ren) running: {}",
        handle.labels().len(),
        handle.labels().join(", ")
    );
    let outcomes = handle.join().await;
    let mut all_ok = true;
    for outcome in &outcomes {
        if !outcome.ok() {
            all_ok = false;
        }
        println!(
            "{}: [{}] {}",
            outcome.label,
            outcome.status.kind(),
            outcome.summary.replace('\n', " ")
        );
    }
    let log = bus.log();
    if log.is_empty() {
        println!("wave: bus transcript empty (no inter-agent messages this run)");
    } else {
        println!("wave: bus transcript ({} message(s)):", log.len());
        for msg in &log {
            println!("  #{} {} -> {}: {}", msg.seq, msg.from, msg.to, msg.text);
        }
    }
    if !all_ok {
        std::process::exit(1);
    }
    Ok(())
}
