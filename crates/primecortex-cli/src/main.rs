//! `primecortex` binary: persistent daily-use CLI.
//!
//! Commands: `run`, `repl`/`chat`, `tui`, `sessions …`, `models`, `doctor`,
//! `voice status`, `memory …`, `skills …`, `schedule …`, plus the existing
//! `eval`/`bench`/`serve`/`acp`.
//!
//! Configuration via env (never flags, never logged):
//!   PRIMECORTEX_BASE_URL (default https://openrouter.ai/api/v1)
//!   PRIMECORTEX_API_KEY  (required for live mode)
//!   PRIMECORTEX_MODEL    (default anthropic/claude-sonnet-4)
//!   PRIMECORTEX_SIDE_MODEL (optional cheap model id for side-calls — reflection/profile/compaction; empty/unset = Reviewer/Compactor role routing unchanged)
//!   PRIMECORTEX_PROVIDER (default openrouter; override slug when using a custom endpoint)
//!   PRIMECORTEX_REASONING (default max)
//!   PRIMECORTEX_DATA_DIR (session/memory/skills/schedule storage root)
//!   PRIMECORTEX_TELEGRAM_BOT_TOKEN / _ALLOWED_CHAT_IDS / _API_BASE (`telegram` gateway only)
//!   PRIMECORTEX_TRIFECTA (off|confirm|block; lethal-trifecta egress policy, default confirm)
//!   PRIMECORTEX_VERIFY_FILTER=1 (opt-in fast verify: `verify:`-marked cargo test runs via shell.run become filtered --lib runs; see shell.run tool description)
//!   PRIMECORTEX_SHARED_CARGO_TARGET (opt-in: sets CARGO_TARGET_DIR for shell.run children to this path)
//!
//! Without an API key the binary uses the deterministic fake provider
//! so every command works offline in tests.

mod cli;
mod commands;

use cli::agent_build::*;
use commands::*;
use cli::flags::*;
use cli::provider::*;
use cli::usage::USAGE;
use primecortex_acp::AcpServer;
use primecortex_cli::tui::runtime::{TuiRuntime, tui_agent, tui_agent_without_approver};
use primecortex_cli::tui::state::Key as TuiKey;
use primecortex_cli::{
    MEMORY_DB_NAME, SCHEDULE_FILE_NAME, SESSION_DB_NAME, approve_all_approver, data_dir_from_env,
    deny_all_approver, ensure_dir, grep_sessions, open_job_registry, open_memory_store,
    open_session_store, parse_approval_answer, render_jsonl, render_markdown,
    render_transcript_json, resolve_data_dir, skills_dir, stdin_is_terminal, terminal_approver,
};
use primecortex_core::{Agent, AgentConfig, SessionSink, SessionStore, StoreSink};
use primecortex_eval::{Scenario, run_scenarios};
use primecortex_orchestrate::JobRegistry;
use primecortex_orchestrate::{ChildTask, Heartbeat, WaveConfig, run_wave_with};
use primecortex_provider::Provider;
use primecortex_provider::catalog::{PROVIDER_CATALOG, ProvidersConfig, find_provider, mask_key};
use primecortex_provider::fake::FakeProvider;
use primecortex_provider::openai_compatible::{OpenAiCompatibleConfig, OpenAiCompatibleProvider};
use primecortex_provider::retry::RetryConfig;
use primecortex_provider::routing::{ModelRole, ProviderRegistry, RoleRoute, RoutingConfig};
use primecortex_skills::{SkillRegistry, render_skill_md};
use primecortex_tools::{
    HarnessProfile, LoadedMcp, Tool, ToolContext, ToolRegistry, VoiceSpeakTool, builtin_registry,
    load_mcp_into, mcp_config_path, profiled_registry, voice_status,
};
use primecortex_types::{
    ContentPart, MemoryEntry, MemoryKind, Message, PrimeCortexError, Role, Session, SessionId,
    SkillStatus,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let (command, args): (&str, &[String]) = if argv.is_empty() {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, &[])
    } else if matches!(argv[0].as_str(), "--help" | "-h" | "--version" | "-V") {
        (argv[0].as_str(), &argv[1..])
    } else if argv[0].starts_with('-') {
        let default_cmd = if stdin_is_terminal() { "tui" } else { "repl" };
        (default_cmd, argv.as_slice())
    } else {
        (argv[0].as_str(), &argv[1..])
    };
    // ACP mode: stdout is the JSON-RPC wire, so logs MUST go to stderr.
    let acp_mode = matches!(command, "acp" | "serve");
    let subscriber = tracing_subscriber::fmt().with_env_filter("primecortex=info");
    if acp_mode {
        subscriber.with_writer(std::io::stderr).init();
    } else {
        subscriber.init();
    }

    match command {
        "run" => cmd_run(args).await?,
        "repl" | "chat" => cmd_repl(args).await?,
        "tui" => cmd_tui(args).await?,
        "eval" => {
            // `primecortex eval bench ...` is the artifact-state rig v2
            // (separate command path below); bare `primecortex eval`
            // keeps the legacy text-turn behaviour (with --profile).
            let is_bench = args.first().map(String::as_str) == Some("bench");
            if is_bench {
                cmd_eval_bench(args).await?;
            }
            if !is_bench {
                let flags = parse_flags(args)?;
                // Stable --profile semantics for eval callers: a known
                // profile filters the scenario toolset below; an unknown
                // value prints the unsupported message (with the list)
                // and exits 2 — no panic, no silent rich fallback.
                let profile = profile_or_exit2(&flags);
                let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
                let mut cfg = agent_config(flags.reasoning.as_deref());
                cfg.profile = profile;
                // Eval stays bit-stable by default; the learning layer
                // joins only with an explicit paging budget (reflections
                // off in eval — scores must not depend on run history).
                if !learning_disabled()
                    && let Some(budget) = flags.page_budget.filter(|b| *b > 0).or_else(|| {
                        env_nonempty("PRIMECORTEX_PAGE_BUDGET")
                            .and_then(|v| v.parse::<usize>().ok().filter(|b| *b > 0))
                    })
                {
                    cfg.paging_budget = Some(budget);
                }
                let cwd = cwd(&flags);
                let scenarios = Scenario::builtin();
                let eval_tools = Arc::new(profiled_registry(&registry(), profile));
                let report = run_scenarios(provider, eval_tools, cfg, cwd, &scenarios).await;
                for s in &report.scores {
                    println!("{}: score={:.3} ({} ms)", s.name, s.score, s.millis);
                }
                println!("mean: {:.3}", report.mean);
                if report.mean < 0.5 {
                    std::process::exit(1);
                }
            }
        }
        "serve" | "acp" => {
            // Real ACP agent: newline-delimited JSON-RPC over stdio
            // (Dirigent / agent-client-protocol v1). stdout is the
            // wire — nothing else may print there.
            //
            // Dirigent launches `primecortex serve --acp`; the bare
            // `primecortex acp` spelling stays valid. `--acp` after
            // `serve` is therefore accepted (and ignored beyond
            // selecting this mode, which both spellings share).
            let flags = parse_flags(args)?;
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let cfg = agent_config(flags.reasoning.as_deref());
            let cwd = cwd(&flags);
            eprintln!(
                "PrimeCortex ACP ready (provider={}, model={}); serving JSON-RPC on stdin/stdout",
                provider.slug(),
                provider.default_model()
            );
            // Durable sessions: attach the data-dir session store so
            // session/load + resume replay history after a restart.
            // MCP tools from <data-dir>/mcp.toml join the registry;
            // `_mcp` owns the connections for the server's lifetime.
            let data = data_dir(&flags);
            let store = open_session_store(&data)?;
            let (tools, _mcp) = registry_with_mcp(&data).await?;
            let mut cfg = cfg;
            attach_learning(
                &mut cfg,
                &flags,
                &store,
                &data,
                pick_provider_for_review(&flags),
            );
            let server = Arc::new(
                build_acp_server(provider, tools, cfg, cwd, &flags).with_session_store(store),
            );
            primecortex_acp::serve_stdio(server).await?;
        }
        "sessions" => {
            if args.first().map(String::as_str) == Some("resume") {
                // `sessions resume <id>` == `repl <id>`.
                let rest: &[String] = &args[1..];
                cmd_repl(rest).await?;
            } else {
                cmd_sessions(args)?;
            }
        }
        "models" => cmd_models(args).await?,
        "doctor" => {
            let online = args.iter().any(|a| a == "--online");
            cmd_doctor(args, online).await?;
        }
        "voice" => cmd_voice(args).await?,
        "web" => cmd_web(args).await?,
        "auth" => cmd_auth(args)?,
        "telegram" => cmd_telegram(args).await?,
        "discord" => cmd_discord(args).await?,
        "slack" => cmd_slack(args).await?,
        "nextcloud-talk" | "talk" => cmd_nextcloud_talk(args).await?,
        "whatsapp" => cmd_whatsapp(args).await?,
        "handoff" => cmd_handoff(args).await?,
        "mcp" => cmd_mcp(args).await?,
        "github" => cmd_github(args)?,
        "setup" | "onboard" => cmd_setup(args)?,
        "memory" => cmd_memory_async(args).await?,
        "skills" => cmd_skills(args).await?,
        "schedule" => cmd_schedule(args).await?,
        "wave" => cmd_wave(args).await?,
        "batch" => cmd_batch(args).await?,
        "daemon" => cmd_daemon(args).await?,
        "harness" => cmd_harness(args)?,
        "refine" => cmd_refine(args).await?,
        "goal" => cmd_goal(args).await?,
        "rollback" => cmd_rollback(args).await?,
        "reflect" => cmd_reflect(args).await?,
        "playbook" => cmd_playbook(args).await?,
        "teams" => cmd_teams(args).await?,
        "team" | "team-sync" => cmd_team_sync(args).await?,
        "inbox" => cmd_inbox(args)?,
        "connectors" => cmd_connectors(args).await?,
        "version" | "--version" | "-V" => {
            println!("primecortex {}", env!("CARGO_PKG_VERSION"));
        }
        "routines" => cmd_routines(args).await?,
        "plugins" => cmd_plugins(args)?,
        "providers" => cmd_providers(args, false)?,
        "connect" => cmd_providers(args, true)?,
        "oauth" => cmd_oauth(args).await?,
        "vault" => cmd_vault(args)?,
        "a2a" => cmd_a2a(args).await?,
        "audit" => cmd_audit(args)?,
        "bench" => {
            // Cross-harness fake bench (--external probes foreign CLIs honestly;
            // --probe-only reports the probe alone and always exits 0).
            let flags = parse_flags(args)?;
            if flags.probe_only {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
                // Exit 0 even when nothing is installed: a probe is a
                // report, not a measurement. Default bench behaviour
                // (fake scenarios + mean gate) is unchanged below.
                return Ok(());
            }
            let provider = pick_provider_for_role(&flags, flags_role(&flags))?;
            let cwd = cwd(&flags);
            let mut fake = FakeProvider::text_only("ready");
            fake.tool_calls = vec![primecortex_provider::ToolCallRequest {
                id: "c1".to_owned(),
                name: "fs.read".to_owned(),
                arguments: serde_json::json!({ "path": "Cargo.toml" }),
            }];
            let rows = primecortex_eval::run_fake_bench(
                Arc::new(fake),
                registry(),
                flags_agent_config(&flags),
                cwd,
            )
            .await;
            let _ = provider;
            for row in &rows {
                println!(
                    "{}: score={:.3} ({} ms) {}",
                    row.scenario,
                    row.score,
                    row.millis,
                    if row.passed { "PASS" } else { "FAIL" }
                );
            }
            let mean = if rows.is_empty() {
                0.0
            } else {
                rows.iter().map(|r| r.score).sum::<f32>() / rows.len() as f32
            };
            println!("mean: {mean:.3}");
            if flags.external {
                for harness in primecortex_eval::ExternalHarness::known() {
                    match harness.probe() {
                        Some(path) => {
                            println!("external {}: installed ({})", harness.name, path.display());
                        }
                        None => {
                            println!("external {}: not installed", harness.name);
                        }
                    }
                }
            }
            if mean < 0.5 {
                std::process::exit(1);
            }
        }
        "--help" | "-h" | "help" => println!("{USAGE}"),
        other => {
            eprintln!("unknown command: {other}\n{USAGE}");
            std::process::exit(2);
        }
    }
    let _ = parse_approval_answer(None); // exercised by lib tests; keeps import honest
    let _ = StoreSink::new; // re-exported sink type stays linked for docs
    Ok(())
}
