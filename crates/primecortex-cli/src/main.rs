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
//!   PRIMECORTEX_REASONING (default high, the core AgentConfig default; `--reasoning` flag and routing-config per-role effort layer above/below it — see CLI-9 precedence in `resolve_reasoning_effort`)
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
mod self_manage_tools;

use cli::USAGE;
use commands::*;
use primecortex_cli::{parse_approval_answer, stdin_is_terminal};
use primecortex_core::StoreSink;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    primecortex_provider::tls::choose_tls();
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // Started by desktop control only, see `POINTER_WATCH`.
    if let [first, pid] = argv.as_slice()
        && first == primecortex_desktop_control::POINTER_WATCH
        && let Ok(pid) = pid.parse()
    {
        primecortex_desktop_control::watch_pointer(pid);
        return Ok(());
    }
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

    // Strict CLI gate (T8B/C12): `<cmd> --help` prints the
    // subcommand usage; bounded commands get flag/positional
    // validation with exit 2 before any handler runs.
    cli::flags::pre_dispatch(command, args);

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
                cmd_eval_legacy(args).await?;
            }
        }
        "serve" | "acp" => cmd_acp_serve(args).await?,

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
        "learning" => cmd_learning(args).await?,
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
        "trust" => cmd_trust(args)?,
        "untrust" => cmd_untrust(args)?,
        "bench" => {
            if args.first().map(String::as_str) == Some("harness") {
                cmd_bench_harness(&args[1..]).await?;
            } else if args.first().map(String::as_str) == Some("serve-fixtures") {
                cmd_bench_serve_fixtures(&args[1..])?;
            } else if args.first().map(String::as_str) == Some("score") {
                cmd_bench_score(&args[1..])?;
            } else {
                cmd_bench(args).await?;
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
