//! Status/info subcommands: `models`, `doctor`, and `voice status`.

use super::*;

pub(crate) async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
    if args.first().map(String::as_str) == Some("sync") {
        let flags = parse_flags(&args[1..])?;
        let dir = data_dir(&flags);
        let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned());
        let cat = primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
            .await
            .map_err(|e| anyhow::anyhow!("models.dev sync failed: {e}"))?;
        println!(
            "synced {} providers ({} models) from {url} -> {}",
            cat.provider_count(),
            cat.model_count(),
            dir.join("models_dev_cache.json").display()
        );
        return Ok(());
    }
    let flags = parse_flags(args)?;
    if fake_wins(&flags) {
        println!("fake provider: model listing unsupported (deterministic fake has no catalogue)");
        println!("default model: fake-model");
        return Ok(());
    }
    // Same path as run/repl/tui/acp/eval/schedule: routing config when
    // named, else env-live, else honest no-key note. A broken named
    // config fails loudly (Err), never a silent fake listing.
    let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
    if provider.slug() == "fake" && env_nonempty("PRIMECORTEX_API_KEY").is_none() {
        println!("no API key configured (PRIMECORTEX_API_KEY is unset)");
        println!(
            "set PRIMECORTEX_API_KEY (and PRIMECORTEX_BASE_URL if needed), or pass --fake to see the offline fake."
        );
        println!(
            "default model would be: {}",
            env_nonempty("PRIMECORTEX_MODEL")
                .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned())
        );
        return Ok(());
    }
    match provider.list_models().await {
        Ok(models) => {
            println!("provider={} ({} models)", provider.slug(), models.len());
            for m in &models {
                match &m.owned_by {
                    Some(owner) => println!("{}  ({owner})", m.id),
                    None => println!("{}", m.id),
                }
            }
            Ok(())
        }
        Err(PrimeCortexError::Unsupported(msg)) => {
            println!("model listing unsupported: {msg}");
            println!("default model: {}", provider.default_model());
            Ok(())
        }
        Err(e) => {
            eprintln!("error listing models: {e}");
            std::process::exit(1);
        }
    }
}

/// One-line `browser:` summary for `doctor`: binary + status, and
/// on a launch failure the classified hint plus the single most
/// relevant stderr line (never the multi-line tail or backtrace
/// frames; the full bounded tail stays in tool errors).
fn browser_doctor_line(browser: &ChromiumDoctorReport) -> String {
    match (&browser.binary, &browser.problem) {
        (Some(bin), None) => format!(
            "  browser:   {bin} — ok ({} ms)",
            browser.elapsed.map(|d| d.as_millis()).unwrap_or(0)
        ),
        (Some(bin), Some(problem)) => match (&browser.hint, &browser.stderr_line) {
            (Some(hint), Some(line)) => {
                format!("  browser:   {bin} — failed: {hint} (stderr: {line})")
            }
            _ => format!("  browser:   {bin} — failed: {problem}"),
        },
        (None, Some(problem)) => format!("  browser:   {problem}"),
        (None, None) => "  browser:   unknown".to_owned(),
    }
}

/// Accumulated `doctor` failure verdicts (CLI-7): any printed
/// ERROR/problem/failed line sets its flag, and `cmd_doctor` exits 1
/// when any is set — health gates must be able to trust the code.
#[derive(Debug, Default)]
pub(crate) struct DoctorProblems {
    pub(crate) config: bool,
    pub(crate) route: bool,
    pub(crate) data_dir: bool,
    pub(crate) browser: bool,
    pub(crate) probe: bool,
}

impl DoctorProblems {
    #[must_use]
    pub(crate) const fn has_problems(&self) -> bool {
        self.config || self.route || self.data_dir || self.browser || self.probe
    }
}

pub(crate) async fn cmd_doctor(args: &[String], online: bool) -> anyhow::Result<()> {
    let flags = parse_flags(args)?;
    let dir = data_dir(&flags);
    let base = env_nonempty("PRIMECORTEX_BASE_URL")
        .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned());
    let model = flags
        .common
        .model
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_MODEL"))
        .unwrap_or_else(|| "anthropic/claude-sonnet-4".to_owned());
    let slug = env_nonempty("PRIMECORTEX_PROVIDER").unwrap_or_else(|| "openrouter".to_owned());
    let reasoning = flags
        .agent
        .reasoning
        .clone()
        .or_else(|| env_nonempty("PRIMECORTEX_REASONING"))
        .unwrap_or_else(|| AgentConfig::default().reasoning_effort);
    let key_set = env_nonempty("PRIMECORTEX_API_KEY").is_some();
    let mut problems = DoctorProblems::default();
    let role = flags_role(&flags);
    let routing_path = routing_source(&flags);
    let routed = load_routing_config(&flags);

    println!("primecortex doctor (offline config check — no model calls)");
    println!("  base_url:  {base}");
    println!("  provider:  {slug}");
    println!("  model:     {model}");
    println!("  reasoning: {reasoning}");
    println!("  role:      {}", role.as_str());
    match (&routing_path, &routed) {
        (Some(path), Ok(Some(_))) => {
            println!("  config:    {} (parsed)", path.display());
        }
        (Some(path), Ok(None)) => {
            println!("  config:    {} (named but not loaded)", path.display());
        }
        (Some(path), Err(e)) => {
            problems.config = true;
            println!("  config:    {} (ERROR: {e})", path.display());
        }
        (None, _) => println!("  config:    (none — env-live/fake path)"),
    }
    let routed_cfg = routed.as_ref().ok().and_then(|v| v.as_ref());
    if let Some(cfg) = routed_cfg {
        for r in ModelRole::all() {
            match cfg.resolve(r) {
                Ok(res) => println!(
                    "  route[{:<9}] {} {} wire={} effort={}",
                    r.as_str(),
                    res.slug,
                    res.model,
                    res.wire.as_str(),
                    res.reasoning_effort.as_deref().unwrap_or("-")
                ),
                Err(e) => {
                    problems.route = true;
                    println!("  route[{:<9}] ERROR: {e}", r.as_str());
                }
            }
        }
    }
    let compaction_budget = flags
        .agent
        .max_context_tokens
        .or_else(|| env_nonempty("PRIMECORTEX_MAX_CONTEXT_TOKENS").and_then(|v| v.parse().ok()))
        .unwrap_or(0);
    println!(
        "  compaction: {}",
        if compaction_budget > 0 {
            format!("token budget {compaction_budget} (Compactor role)")
        } else {
            "disabled (legacy hook truncation only)".to_owned()
        }
    );
    println!("  data_dir:  {}", dir.display());
    // Learning mode + holdout arms (T9): opt-in state and persisted
    // arm counts from the session store (read-side only).
    println!(
        "  learning:  {}",
        if learning_enabled(&flags) {
            "on (opt-in)"
        } else {
            "off (default; --learning / PRIMECORTEX_LEARNING=1 / config learning=true)"
        }
    );
    match open_session_store(&dir) {
        Ok(sessions) => match sessions.holdout_session_inputs(&std::collections::HashMap::new()) {
            Ok(inputs) => {
                let on = inputs
                    .iter()
                    .filter(|i| i.arm == Some(primecortex_core::HoldoutArm::On))
                    .count();
                let holdout = inputs
                    .iter()
                    .filter(|i| i.arm == Some(primecortex_core::HoldoutArm::Holdout))
                    .count();
                let unassigned = inputs.iter().filter(|i| i.arm.is_none()).count();
                println!(
                    "  holdout:   arms on={on} holdout={holdout} unassigned={unassigned} (default split {}%; PRIMECORTEX_HOLDOUT_PCT overrides)",
                    primecortex_core::DEFAULT_HOLDOUT_PCT
                );
            }
            Err(e) => println!("  holdout:   unavailable ({e})"),
        },
        Err(e) => println!("  holdout:   unavailable ({e})"),
    }
    println!(
        "  api_key:   {}",
        if key_set {
            "set (hidden)"
        } else {
            "NOT SET — live modes fall back to the fake provider"
        }
    );

    // Local store writability probe (creates the data dir when missing).
    match ensure_dir(&dir) {
        Ok(()) => println!("  data_dir:  writable/creatable: yes"),
        Err(e) => {
            problems.data_dir = true;
            println!("  data_dir:  problem: {e}");
        }
    }
    let session_db = dir.join(SESSION_DB_NAME);
    println!(
        "  session_db: {}",
        if session_db.exists() {
            "present"
        } else {
            "absent (created on first run)"
        }
    );
    let memory_db = dir.join(MEMORY_DB_NAME);
    println!(
        "  memory_db:  {}",
        if memory_db.exists() {
            "present"
        } else {
            "absent (created on first memory use)"
        }
    );
    let schedule = dir.join(SCHEDULE_FILE_NAME);
    let schedule_cdb = dir.join(SCHEDULE_DB_NAME);
    println!(
        "  schedule:   {}",
        if schedule_cdb.exists() || schedule.exists() {
            "present"
        } else {
            "absent (no jobs persisted yet)"
        }
    );

    // Browser check (T26): locate a Chromium binary and make one
    // real headless launch with the production argv (loopback
    // only, no network), reporting the classified hint when the
    // browser cannot start in this environment.
    let browser = chromium_doctor_report().await;
    if browser.problem.is_some() {
        problems.browser = true;
    }
    println!("{}", browser_doctor_line(&browser));

    if key_set && online {
        // Explicit --online: endpoint probe only (GET /models or the
        // Ollama tags API) — never a model/completion call. A failed
        // probe is a diagnostic line and a doctor problem (CLI-7).
        let api_key = env_nonempty("PRIMECORTEX_API_KEY").unwrap_or_default();
        if slug == "ollama" {
            let trimmed = base.trim_end_matches('/');
            let ollama_base = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
            match primecortex_provider::probe_ollama(ollama_base).await {
                Ok(models) => {
                    println!("  online:    probe ok — {} ollama model(s)", models.len());
                    for m in &models {
                        println!("             {} [{}]", m.name, m.capabilities.join(", "));
                    }
                    println!("  verdict:   config complete; endpoint reachable");
                }
                Err(e) => {
                    problems.probe = true;
                    println!("  online:    probe failed — endpoint unreachable ({e})");
                    println!("  verdict:   config set, but endpoint probe failed");
                }
            }
        } else {
            match primecortex_provider::probe_openai_models(&base, &api_key).await {
                Ok(ids) => {
                    println!(
                        "  online:    probe ok — GET /models returned {} model(s)",
                        ids.len()
                    );
                    println!("  verdict:   config complete; endpoint reachable");
                }
                Err(e) => {
                    problems.probe = true;
                    println!("  online:    probe failed — endpoint unreachable ({e})");
                    println!("  verdict:   config set, but endpoint probe failed");
                }
            }
        }
    } else if key_set {
        println!("  online:    skipped (pass --online to allow an endpoint probe via `models`)");
        println!("  verdict:   config complete for live mode (offline check only)");
    } else {
        println!("  online:    skipped (no API key)");
        println!("  verdict:   offline/fake mode ready; set PRIMECORTEX_API_KEY for live turns");
    }
    // CLI-7: the full report above is printed either way, but any
    // ERROR/problem/failed verdict makes the exit code honest.
    if problems.has_problems() {
        eprintln!("doctor: problems found (see report above)");
        std::process::exit(1);
    }
    Ok(())
}

pub(crate) async fn cmd_voice(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("status");
    match sub {
        "status" => {
            // Configuration probe only: env presence + file existence
            // + real TTS backend detection. No model call, no audio
            // read, so this is safe anywhere.
            println!("{}", voice_status().render());
            Ok(())
        }
        "speak" => {
            // `primecortex voice speak "<text>" [--out PATH] [--cwd DIR]`
            let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
            let flags = parse_flags(rest)?;
            let text = flags.common.positional.join(" ");
            if text.trim().is_empty() {
                eprintln!("usage: primecortex voice speak \"<text>\" [--out PATH] [--cwd DIR]");
                std::process::exit(2);
            }
            let output_path = flags
                .cmd
                .out
                .clone()
                .unwrap_or_else(|| "speak.wav".to_owned());
            let workdir = cwd(&flags);
            let tool = VoiceSpeakTool::new();
            let ctx = ToolContext {
                cwd: workdir.clone(),
                session_id: "voice-speak-cli".to_owned(),
            };
            match tool
                .run(
                    &ctx,
                    serde_json::json!({"text": text, "output_path": output_path}),
                )
                .await
            {
                Ok(out) => {
                    println!(
                        "voice.speak: backend={} bin={} bytes={} path={} wav_magic_ok={}",
                        out.content["backend"],
                        out.content["bin"],
                        out.content["bytes"],
                        out.content["output_path"],
                        out.content["wav_magic_ok"]
                    );
                    Ok(())
                }
                Err(PrimeCortexError::Unsupported(msg)) => {
                    eprintln!("voice.speak unsupported: {msg}");
                    std::process::exit(1);
                }
                Err(e) => {
                    eprintln!("voice.speak error: {e}");
                    std::process::exit(1);
                }
            }
        }
        other => {
            eprintln!(
                "unknown voice subcommand: {other}\nusage: primecortex voice status|voice speak \"<text>\" [--out PATH]"
            );
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
#[path = "doctor_tests.rs"]
mod tests;
