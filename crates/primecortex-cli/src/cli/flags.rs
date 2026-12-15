//! Global flag parsing (`Flags`/`parse_flags`) and flag-derived helpers
//! shared by every subcommand.

use super::*;

// ---------------------------------------------------------------------------
// Tiny flag parsing (no clap: prompt text must allow arbitrary words)
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
pub(crate) struct Flags {
    pub(crate) positional: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) reasoning: Option<String>,
    pub(crate) data_dir: Option<PathBuf>,
    pub(crate) approve_all: bool,
    pub(crate) deny_gated: bool,
    pub(crate) fake: bool,
    pub(crate) online: bool,
    pub(crate) format: Option<String>,
    pub(crate) at: Option<usize>,
    pub(crate) limit: Option<usize>,
    pub(crate) provider: Option<String>,
    pub(crate) kind: Option<String>,
    pub(crate) score: Option<f32>,
    pub(crate) save: bool,
    pub(crate) interval: Option<u64>,
    pub(crate) max_concurrent: Option<usize>,
    pub(crate) catch_up: Option<String>,
    pub(crate) acp: bool,
    /// Routing role for this invocation (`--role worker|planner|...`).
    pub(crate) role: Option<String>,
    /// Vector recall for `memory recall` (`--vector`): mix cosine
    /// similarity into the hybrid score via the configured embedder.
    pub(crate) vector: bool,
    /// Web server port (`--port`, `primecortex web`).
    pub(crate) port: Option<u16>,
    /// Web server bind host (`--host`, `primecortex web`).
    pub(crate) host: Option<String>,
    /// Self-Refine rounds (`--self-refine N`, core option; clamped 0..=8).
    pub(crate) self_refine: Option<usize>,
    /// Delegation depth cap (`--delegation-depth N` for `web`, 1..=8).
    pub(crate) delegation_depth: Option<u8>,
    /// Voice output path (`--out`, `voice speak`).
    pub(crate) out: Option<String>,
    /// Routing config TOML path (`--config` / `$PRIMECORTEX_CONFIG`).
    pub(crate) config: Option<PathBuf>,
    /// Compaction token budget (`--max-context-tokens`).
    pub(crate) max_context_tokens: Option<usize>,
    /// Newest messages kept verbatim by compaction (`--keep-recent`).
    pub(crate) keep_recent: Option<usize>,
    /// Bounded autonomous mode (`--autonomous`): `run` then iterates
    /// over the multi-line prompt's goals instead of one turn; `repl`
    /// caps turns/tokens/time. See [`flags_autonomous_budget`].
    pub(crate) autonomous: bool,
    /// `--max-turns N` (autonomous/batch turn budget).
    pub(crate) max_turns: Option<usize>,
    /// `--max-tokens N` (autonomous token budget).
    pub(crate) max_tokens: Option<u64>,
    /// `--max-seconds N` (autonomous wall-clock budget / daemon tick).
    pub(crate) max_seconds: Option<u64>,
    /// `--gate-cmd CMD` (autonomous quality gate; exit 0 = passed).
    pub(crate) gate_cmd: Option<String>,
    /// `--output FILE` (batch JSONL destination; `-` = stdout).
    pub(crate) output: Option<String>,
    /// `--daemon-heartbeat "id|prompt|seconds"` (daemon start; repeatable).
    /// Separate from `heartbeat` (schedule-run seconds interval) so both
    /// wave-6 surfaces keep working: daemon specs vs ticker wake interval.
    pub(crate) daemon_heartbeats: Vec<String>,
    /// Heartbeat interval for `schedule run` (`--heartbeat SECONDS`).
    pub(crate) heartbeat: Option<u64>,
    /// Wave child count for `primecortex wave "<prompt>" --agents N`.
    pub(crate) agents: Option<usize>,
    /// Personality preset (`--personality NAME` / /personality).
    pub(crate) personality: Option<String>,
    /// MemGPT paging budget in estimated tokens (`--page-budget N`
    /// / `$PRIMECORTEX_PAGE_BUDGET`); `0`/unset = paging off.
    pub(crate) page_budget: Option<usize>,
    /// Session id for `goal` subcommands (`--session ID`).
    pub(crate) session: Option<String>,
    /// Latest-checkpoint rollback for `rollback` (`--latest`).
    pub(crate) latest: bool,
    /// Force flag for `memory reflect --force` (reflect even below
    /// the importance threshold).
    pub(crate) force: bool,
    /// Cross-harness probe for `bench` (`--external`): report foreign
    /// binaries as installed/not-installed (never spawns them here).
    pub(crate) external: bool,
    /// Probe-only `bench` (`--probe-only`): report foreign harnesses
    /// as installed/not-installed and exit 0 — no fake scenarios run.
    pub(crate) probe_only: bool,
    /// `--harness` (wave: force the spawned-wave path with bus display).
    pub(crate) harness: bool,
    /// `--focus TEXT` (refine: narrows the reflector's attention).
    pub(crate) focus: Option<String>,
    /// Raw transcript payload for `skills extract` (`--text`).
    pub(crate) text: Option<String>,
    /// Transcript file path for `skills extract` (`--file`).
    pub(crate) file: Option<String>,
    /// Harness profile (`--profile rich|minimal|bash-only`, else
    /// `$PRIMECORTEX_PROFILE`, else `rich`). Raw string here;
    /// validated by [`profile_or_exit2`] on agent-building commands.
    pub(crate) profile: Option<String>,
    /// Include cwd context files in `skills audit` (`--context`:
    /// AGENTS.md/SOUL.md/CLAUDE.md when present).
    pub(crate) context: bool,
    /// Action audit lookback window in days (`audit --days N`).
    pub(crate) days: Option<i64>,
    /// Export one session as OpenTelemetry OTLP JSON (`audit --otel ID`).
    pub(crate) otel: Option<String>,
    /// Custom endpoint base URL (`providers connect --base-url URL`).
    pub(crate) base_url: Option<String>,
    /// `--help`/`-h` requested for this subcommand (handler prints
    /// the subcommand usage; `main` intercepts before dispatch too).
    pub(crate) help: bool,
    /// Gateway any-sender opt-in (`--allow-any-sender`): admits a `*`
    /// allowlist on discord/slack/whatsapp/nextcloud gateways.
    pub(crate) allow_any_sender: bool,
    /// Gateway remote-execution acknowledgement
    /// (`--i-understand-remote-exec`): required alongside gateway
    /// `--approve-all` so chat senders cannot silently get tool
    /// execution.
    pub(crate) i_understand_remote_exec: bool,
}

pub(crate) fn parse_flags(args: &[String]) -> anyhow::Result<Flags> {
    cli_parse_or_exit2(args)
}

/// Strict parse with process exit code 2 on any invalid invocation.
///
/// Every direct caller in `commands/*` gets spec-compliant exit
/// codes (C12) without changing their `?` plumbing: invalid numeric
/// values, missing flag values and unknown flags print
/// `error: <flag-named message>` to stderr and exit 2, matching the
/// usage-error convention already used across the commands.
pub(crate) fn cli_parse_or_exit2(args: &[String]) -> anyhow::Result<Flags> {
    match parse_flags_inner(args) {
        Ok(flags) => Ok(flags),
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    }
}

/// Value-taking flag names (space and `=` forms) for the strict
/// pre-scan in [`parse_flags_inner`].
const VALUE_FLAGS: &[&str] = &[
    "cwd",
    "model",
    "reasoning",
    "data-dir",
    "format",
    "at",
    "limit",
    "provider",
    "kind",
    "score",
    "eval-score",
    "interval",
    "max-concurrent",
    "catch-up",
    "role",
    "port",
    "host",
    "out",
    "self-refine",
    "delegation-depth",
    "config",
    "max-context-tokens",
    "keep-recent",
    "heartbeat",
    "agents",
    "page-budget",
    "personality",
    "profile",
    "session",
    "days",
    "otel",
    "base-url",
    "max-turns",
    "max-tokens",
    "max-seconds",
    "gate-cmd",
    "output",
    "focus",
    "text",
    "file",
    "daemon-heartbeat",
];

/// Boolean flag names for the strict pre-scan.
const BOOL_FLAGS: &[&str] = &[
    "acp",
    "latest",
    "force",
    "external",
    "probe-only",
    "approve-all",
    "deny-gated",
    "vector",
    "fake",
    "online",
    "save",
    "autonomous",
    "harness",
    "context",
    "allow-any-sender",
    "i-understand-remote-exec",
    "help",
];

fn is_known_flag_token(token: &str) -> bool {
    if token == "-h" {
        return true;
    }
    let Some(rest) = token.strip_prefix("--") else {
        return false;
    };
    let name = rest.split('=').next().unwrap_or(rest);
    VALUE_FLAGS.contains(&name) || BOOL_FLAGS.contains(&name)
}

/// Strict pre-scan: missing values and invalid numeric values are
/// errors naming the flag (previously they silently became defaults).
/// String flag values are consumed verbatim (existing behaviour);
/// numeric values must parse, including the `--flag=value` form.
fn validate_flag_values(args: &[String]) -> anyhow::Result<()> {
    fn check_numeric(flag: &str, value: &str) -> anyhow::Result<()> {
        let bad =
            |want: &str| anyhow::anyhow!("invalid value for {flag}: {value:?} (expected {want})");
        match flag {
            "--at"
            | "--limit"
            | "--max-concurrent"
            | "--self-refine"
            | "--max-context-tokens"
            | "--keep-recent"
            | "--agents"
            | "--page-budget"
            | "--max-turns" => {
                value
                    .parse::<usize>()
                    .map_err(|_| bad("a non-negative integer"))?;
            }
            "--interval" | "--max-tokens" | "--max-seconds" => {
                value
                    .parse::<u64>()
                    .map_err(|_| bad("a non-negative integer"))?;
            }
            // Legacy compat: `daemon start --heartbeat "id|prompt|secs"`
            // predates `--daemon-heartbeat`; the pipe form is routed
            // to `daemon_heartbeats` by the parser loop (the daemon
            // handler strictly validates the spec). Bare junk errors.
            "--heartbeat" => {
                if value.parse::<u64>().is_err() && !value.contains('|') {
                    return Err(bad("a non-negative integer"));
                }
            }
            "--port" => {
                value
                    .parse::<u16>()
                    .map_err(|_| bad("a port number (0..=65535)"))?;
            }
            "--delegation-depth" => {
                value
                    .parse::<u8>()
                    .map_err(|_| bad("an integer (0..=255)"))?;
            }
            "--days" => {
                value.parse::<i64>().map_err(|_| bad("an integer"))?;
            }
            "--score" | "--eval-score" => {
                value.parse::<f32>().map_err(|_| bad("a number"))?;
            }
            _ => {}
        }
        Ok(())
    }

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            break;
        }
        if let Some(eq) = arg.strip_prefix("--").and_then(|s| s.split_once('=')) {
            let (name, value) = eq;
            let flag = format!("--{name}");
            if !VALUE_FLAGS.contains(&name) && !BOOL_FLAGS.contains(&name) {
                anyhow::bail!("unknown flag: {flag}");
            }
            if BOOL_FLAGS.contains(&name) {
                anyhow::bail!("flag {flag} takes no value");
            }
            check_numeric(&flag, value)?;
            i += 1;
            continue;
        }
        if arg == "-h" || arg == "--help" {
            i += 1;
            continue;
        }
        if let Some(name) = arg.strip_prefix("--") {
            let flag = format!("--{name}");
            if BOOL_FLAGS.contains(&name) {
                i += 1;
                continue;
            }
            if VALUE_FLAGS.contains(&name) {
                let Some(value) = args.get(i + 1) else {
                    anyhow::bail!("flag {flag} requires a value");
                };
                // A following known flag means the value is missing
                // (the main loop would otherwise swallow it silently
                // for string flags only when it parses as a number —
                // numeric flags fail below either way).
                if is_known_flag_token(value) {
                    anyhow::bail!("flag {flag} requires a value");
                }
                check_numeric(&flag, value)?;
                i += 2;
                continue;
            }
            anyhow::bail!("unknown flag: {flag}");
        }
        i += 1;
    }
    Ok(())
}

fn parse_flags_inner(args: &[String]) -> anyhow::Result<Flags> {
    validate_flag_values(args)?;
    let mut flags = Flags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        let mut take_value = |name: &str, flags: &mut Flags| -> anyhow::Result<String> {
            let _ = name;
            let _ = flags;
            anyhow::bail!("flag {arg} requires a value")
        };
        match arg.as_str() {
            "--cwd" => {
                i += 1;
                flags.cwd = Some(args.get(i).cloned().unwrap_or_default());
                let _ = &mut take_value;
            }
            "--model" => {
                i += 1;
                flags.model = args.get(i).cloned();
            }
            "--reasoning" => {
                i += 1;
                flags.reasoning = args.get(i).cloned();
            }
            "--data-dir" => {
                i += 1;
                flags.data_dir = args.get(i).map(PathBuf::from);
            }
            "--format" => {
                i += 1;
                flags.format = args.get(i).cloned();
            }
            "--at" => {
                i += 1;
                flags.at = args.get(i).and_then(|v| v.parse().ok());
            }
            "--limit" => {
                i += 1;
                flags.limit = args.get(i).and_then(|v| v.parse().ok());
            }
            "--provider" => {
                i += 1;
                flags.provider = args.get(i).cloned();
            }
            "--kind" => {
                i += 1;
                flags.kind = args.get(i).cloned();
            }
            "--score" | "--eval-score" => {
                i += 1;
                flags.score = args.get(i).and_then(|v| v.parse().ok());
            }
            "--acp" => flags.acp = true,
            "--help" | "-h" => flags.help = true,
            "--allow-any-sender" => flags.allow_any_sender = true,
            "--i-understand-remote-exec" => flags.i_understand_remote_exec = true,
            "--interval" => {
                i += 1;
                flags.interval = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-concurrent" => {
                i += 1;
                flags.max_concurrent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--catch-up" => {
                i += 1;
                flags.catch_up = args.get(i).cloned();
            }
            "--role" => {
                i += 1;
                flags.role = args.get(i).cloned();
            }
            "--port" => {
                i += 1;
                flags.port = args.get(i).and_then(|v| v.parse().ok());
            }
            "--host" => {
                i += 1;
                flags.host = args.get(i).cloned();
            }
            "--out" => {
                i += 1;
                flags.out = args.get(i).cloned();
            }
            "--self-refine" => {
                i += 1;
                flags.self_refine = args.get(i).and_then(|v| v.parse().ok());
            }
            "--delegation-depth" => {
                i += 1;
                flags.delegation_depth = args.get(i).and_then(|v| v.parse().ok());
            }
            "--config" => {
                i += 1;
                flags.config = args.get(i).map(PathBuf::from);
            }
            "--max-context-tokens" => {
                i += 1;
                flags.max_context_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--keep-recent" => {
                i += 1;
                flags.keep_recent = args.get(i).and_then(|v| v.parse().ok());
            }
            "--heartbeat" => {
                i += 1;
                // Legacy daemon form `--heartbeat "id|prompt|secs"`:
                // route pipe specs to `daemon_heartbeats` (strictly
                // validated by the daemon handler); numeric values
                // stay the schedule-run interval.
                if let Some(v) = args.get(i) {
                    match v.parse::<u64>() {
                        Ok(n) => flags.heartbeat = Some(n),
                        Err(_) => flags.daemon_heartbeats.push(v.clone()),
                    }
                }
            }
            "--agents" => {
                i += 1;
                flags.agents = args.get(i).and_then(|v| v.parse().ok());
            }
            "--page-budget" => {
                i += 1;
                flags.page_budget = args.get(i).and_then(|v| v.parse().ok());
            }
            "--personality" => {
                i += 1;
                flags.personality = args.get(i).cloned();
            }
            "--profile" => {
                i += 1;
                flags.profile = args.get(i).cloned();
            }
            "--session" => {
                i += 1;
                flags.session = args.get(i).cloned();
            }
            "--latest" => flags.latest = true,
            "--force" => flags.force = true,
            "--external" => flags.external = true,
            "--probe-only" => flags.probe_only = true,
            "--approve-all" => flags.approve_all = true,
            "--deny-gated" => flags.deny_gated = true,
            "--vector" => flags.vector = true,
            "--fake" => flags.fake = true,
            "--online" => flags.online = true,
            "--save" => flags.save = true,
            "--autonomous" => flags.autonomous = true,
            "--harness" => flags.harness = true,
            "--context" => flags.context = true,
            "--days" => {
                i += 1;
                flags.days = args.get(i).and_then(|v| v.parse().ok());
            }
            "--otel" => {
                i += 1;
                flags.otel = args.get(i).cloned();
            }
            "--base-url" => {
                i += 1;
                flags.base_url = args.get(i).cloned();
            }
            "--max-turns" => {
                i += 1;
                flags.max_turns = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-tokens" => {
                i += 1;
                flags.max_tokens = args.get(i).and_then(|v| v.parse().ok());
            }
            "--max-seconds" => {
                i += 1;
                flags.max_seconds = args.get(i).and_then(|v| v.parse().ok());
            }
            "--gate-cmd" => {
                i += 1;
                flags.gate_cmd = args.get(i).cloned();
            }
            "--output" => {
                i += 1;
                flags.output = args.get(i).cloned();
            }
            "--focus" => {
                i += 1;
                flags.focus = args.get(i).cloned();
            }
            "--text" => {
                i += 1;
                flags.text = args.get(i).cloned();
            }
            "--file" => {
                i += 1;
                flags.file = args.get(i).cloned();
            }
            "--daemon-heartbeat" => {
                i += 1;
                if let Some(v) = args.get(i) {
                    flags.daemon_heartbeats.push(v.clone());
                }
            }
            other => {
                if let Some(v) = other.strip_prefix("--cwd=") {
                    flags.cwd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--model=") {
                    flags.model = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--reasoning=") {
                    flags.reasoning = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--data-dir=") {
                    flags.data_dir = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--format=") {
                    flags.format = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--at=") {
                    flags.at = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--limit=") {
                    flags.limit = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--provider=") {
                    flags.provider = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--kind=") {
                    flags.kind = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--score=") {
                    flags.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--eval-score=") {
                    flags.score = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--interval=") {
                    flags.interval = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-concurrent=") {
                    flags.max_concurrent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--catch-up=") {
                    flags.catch_up = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--role=") {
                    flags.role = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--port=") {
                    flags.port = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--host=") {
                    flags.host = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--out=") {
                    flags.out = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--self-refine=") {
                    flags.self_refine = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--delegation-depth=") {
                    flags.delegation_depth = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--config=") {
                    flags.config = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--max-context-tokens=") {
                    flags.max_context_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--keep-recent=") {
                    flags.keep_recent = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-turns=") {
                    flags.max_turns = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-tokens=") {
                    flags.max_tokens = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--max-seconds=") {
                    flags.max_seconds = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--gate-cmd=") {
                    flags.gate_cmd = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--output=") {
                    flags.output = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--focus=") {
                    flags.focus = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--text=") {
                    flags.text = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--file=") {
                    flags.file = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--daemon-heartbeat=") {
                    flags.daemon_heartbeats.push(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--heartbeat=") {
                    match v.parse::<u64>() {
                        Ok(n) => flags.heartbeat = Some(n),
                        Err(_) => flags.daemon_heartbeats.push(v.to_owned()),
                    }
                } else if let Some(v) = other.strip_prefix("--agents=") {
                    flags.agents = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--page-budget=") {
                    flags.page_budget = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--personality=") {
                    flags.personality = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--days=") {
                    flags.days = v.parse().ok();
                } else if let Some(v) = other.strip_prefix("--otel=") {
                    flags.otel = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--profile=") {
                    flags.profile = Some(v.to_owned());
                } else if let Some(v) = other.strip_prefix("--session=") {
                    flags.session = Some(v.to_owned());
                } else if other == "--" {
                    // everything after is positional
                    flags.positional.extend_from_slice(&args[i + 1..]);
                    break;
                } else if other.starts_with("--") {
                    anyhow::bail!("unknown flag: {other}");
                } else {
                    flags.positional.push(other.to_owned());
                }
            }
        }
        i += 1;
    }
    if flags.approve_all && flags.deny_gated {
        anyhow::bail!("--approve-all and --deny-gated are mutually exclusive");
    }
    if let Some(role) = &flags.role
        && ModelRole::parse(role).is_none()
    {
        anyhow::bail!(
            "unknown --role {role:?} (expected planner|worker|reviewer|compactor|embedder)"
        );
    }
    Ok(flags)
}

/// Resolved routing role for this invocation (`--role`, else
/// `$PRIMECORTEX_ROLE`, else Worker).
pub(crate) fn flags_role(flags: &Flags) -> ModelRole {
    flags
        .role
        .as_deref()
        .and_then(ModelRole::parse)
        .or_else(|| {
            env_nonempty("PRIMECORTEX_ROLE")
                .as_deref()
                .and_then(ModelRole::parse)
        })
        .unwrap_or(ModelRole::Worker)
}

pub(crate) fn data_dir(flags: &Flags) -> PathBuf {
    resolve_data_dir(flags.data_dir.as_deref(), data_dir_from_env().as_deref())
}

pub(crate) fn cwd(flags: &Flags) -> String {
    flags.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map_or_else(|_| ".".to_owned(), |p| p.to_string_lossy().into_owned())
    })
}

/// Autonomous budget from flags (`--max-turns`/`--max-tokens`/
/// `--max-seconds`); unset dimensions stay unbounded. Defaults when
/// `--autonomous` is set without explicit caps: turns unbounded,
/// tokens unbounded, time unbounded — the gate still decides success
/// honestly (a budget is a LIMIT, never a success claim).
pub(crate) fn flags_autonomous_budget(flags: &Flags) -> primecortex_orchestrate::AutonomousBudget {
    primecortex_orchestrate::AutonomousBudget {
        max_turns: flags.max_turns,
        max_tokens: flags.max_tokens,
        max_duration: flags.max_seconds.map(std::time::Duration::from_secs),
    }
}

/// Print one autonomous outcome (stop kind + budget accounting + gate
/// verdict). The gate line is the only success evidence; the budget
/// lines are limits.
pub(crate) fn print_autonomous(out: &primecortex_orchestrate::AutonomousOutcome) {
    println!(
        "[autonomous: stop={} turns={} tokens={} elapsed={}s]",
        out.stop.kind(),
        out.turns_run,
        out.total_tokens,
        out.elapsed.as_secs()
    );
    match &out.stop {
        primecortex_orchestrate::AutonomousStop::BudgetExhausted { dimension, detail } => {
            println!(
                "[autonomous: budget exhausted ({dimension}): {detail} — a limit, not a result]"
            );
        }
        primecortex_orchestrate::AutonomousStop::IncompleteTurn { turn } => {
            println!("[autonomous: turn {turn} ended without a clean stop]");
        }
        primecortex_orchestrate::AutonomousStop::FailedTurn { turn, error } => {
            println!("[autonomous: turn {turn} failed: {error}]");
        }
        primecortex_orchestrate::AutonomousStop::Completed => {}
    }
    match &out.gate {
        primecortex_orchestrate::GateOutcome::NotConfigured => {
            println!("[gate: not configured — no success evidence beyond a clean finish]");
        }
        primecortex_orchestrate::GateOutcome::Passed {
            command,
            output_tail,
        } => {
            println!("[gate: PASSED ({command})]");
            if !output_tail.trim().is_empty() {
                println!("{}", output_tail.trim_end());
            }
        }
        primecortex_orchestrate::GateOutcome::Failed {
            command,
            exit_code,
            output_tail,
        } => {
            println!(
                "[gate: FAILED ({command}, exit {})]",
                exit_code.map_or_else(|| "signal/spawn".to_owned(), |c| c.to_string())
            );
            if !output_tail.trim().is_empty() {
                println!("{}", output_tail.trim_end());
            }
        }
    }
}

/// Positional-count contract for commands whose handlers do not
/// validate counts themselves (the C12 gap: e.g. `web` ignored its
/// positionals, so a doubled `web web` worked by accident).
///
/// Returns `(min, max)`; `usize::MAX` max means unbounded (prompt
/// words). Commands absent here either validate internally with
/// exit 2 already (sessions/memory/skills/…) or parse raw args
/// themselves (`eval bench` pilot flags, `handoff -m`) and are
/// deliberately not pre-validated in `main`.
pub(crate) fn positional_bounds(command: &str) -> Option<(usize, usize)> {
    Some(match command {
        "run" | "wave" => (1, usize::MAX),
        "repl" | "chat" | "tui" | "models" => (0, 1),
        "batch" => (1, 1),
        "web" | "telegram" | "discord" | "slack" | "whatsapp" | "nextcloud-talk" | "talk"
        | "doctor" | "setup" | "onboard" | "serve" | "acp" | "version" | "--version" | "-V" => {
            (0, 0)
        }
        _ => return None,
    })
}

/// Validate `flags.positional` against [`positional_bounds`].
/// On mismatch the error names the command and carries its usage
/// line (when [`super::usage::usage_for_command`] has one).
pub(crate) fn validate_positional_count(command: &str, flags: &Flags) -> anyhow::Result<()> {
    let Some((min, max)) = positional_bounds(command) else {
        return Ok(());
    };
    let got = flags.positional.len();
    if got < min || got > max {
        let expected = if min == max {
            format!("exactly {min}")
        } else if max == usize::MAX {
            format!("at least {min}")
        } else {
            format!("{min}..={max}")
        };
        let usage = super::usage::usage_for_command(command).unwrap_or("");
        anyhow::bail!(
            "{command}: expected {expected} positional argument(s), got {got}{}",
            if usage.is_empty() {
                String::new()
            } else {
                format!("\nusage: {usage}")
            }
        );
    }
    Ok(())
}

/// Pre-dispatch CLI gate called from `main` before the command match:
///
/// - `<cmd> --help`/`-h` (before any `--`) prints that subcommand's
///   usage line and exits 0; `help <cmd>` does the same.
/// - Commands in [`positional_bounds`] get a strict [`parse_flags_inner`]
///   pass here so invalid flags/values and wrong positional counts
///   exit 2 with the subcommand usage before any handler runs.
///   All other commands keep their existing handler-side parsing
///   (which now also exits 2 via [`parse_flags`]).
pub(crate) fn pre_dispatch(command: &str, args: &[String]) {
    // `primecortex help <cmd>` -> that subcommand's usage.
    if command == "help"
        && let Some(target) = args.first()
        && let Some(line) = super::usage::usage_for_command(target)
    {
        println!("usage: {line}");
        std::process::exit(0);
    }
    // `<cmd> --help` / `<cmd> -h` before the `--` separator.
    let help_requested = args
        .iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--help" || a == "-h");
    if help_requested {
        match super::usage::usage_for_command(command) {
            Some(line) => println!("usage: {line}"),
            None => println!("{}", super::usage::USAGE),
        }
        std::process::exit(0);
    }
    if positional_bounds(command).is_none() {
        return;
    }
    match parse_flags_inner(args) {
        Ok(flags) => {
            if let Err(e) = validate_positional_count(command, &flags) {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
        Err(e) => {
            eprintln!("error: {e}");
            if let Some(line) = super::usage::usage_for_command(command) {
                eprintln!("usage: {line}");
            }
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod strict_parse_tests {
    use super::parse_flags_inner;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn invalid_numeric_values_are_errors_naming_the_flag() {
        let err = parse_flags_inner(&args(&["--port", "abc"])).expect_err("port abc");
        assert!(err.to_string().contains("--port"), "{err}");
        let err = parse_flags_inner(&args(&["--port=99999"])).expect_err("port range");
        assert!(err.to_string().contains("--port"), "{err}");
        let err = parse_flags_inner(&args(&["--limit", "-1"])).expect_err("limit neg");
        assert!(err.to_string().contains("--limit"), "{err}");
        let err = parse_flags_inner(&args(&["--score=high"])).expect_err("score");
        assert!(err.to_string().contains("--score"), "{err}");
    }

    #[test]
    fn missing_and_unknown_flag_values_are_errors() {
        let err = parse_flags_inner(&args(&["--port"])).expect_err("missing port");
        assert!(err.to_string().contains("--port"), "{err}");
        let err = parse_flags_inner(&args(&["--model", "--fake", "hi"])).expect_err("swallowed");
        assert!(err.to_string().contains("--model"), "{err}");
        let err = parse_flags_inner(&args(&["--bogus"])).expect_err("unknown");
        assert!(err.to_string().contains("--bogus"), "{err}");
        let err = parse_flags_inner(&args(&["--fake=true"])).expect_err("bool value");
        assert!(err.to_string().contains("--fake"), "{err}");
    }

    #[test]
    fn valid_invocations_still_parse() {
        let f = parse_flags_inner(&args(&["--acp"])).expect("serve --acp");
        assert!(f.acp);
        let f = parse_flags_inner(&args(&["--fake", "say ready"])).expect("run fake");
        assert!(f.fake);
        assert_eq!(f.positional, vec!["say ready".to_owned()]);
        let f = parse_flags_inner(&args(&["--port=8765", "--host", "127.0.0.1"])).expect("web");
        assert_eq!(f.port, Some(8765));
        let f = parse_flags_inner(&args(&["--", "--help"])).expect("separator");
        assert_eq!(f.positional, vec!["--help".to_owned()]);
        let f = parse_flags_inner(&args(&["--allow-any-sender"])).expect("any sender");
        assert!(f.allow_any_sender);
        // Legacy `daemon start --heartbeat "id|prompt|secs"` routes
        // to daemon_heartbeats; numeric stays the interval.
        let f = parse_flags_inner(&args(&["--heartbeat", "probe|ping|3600"])).expect("legacy hb");
        assert_eq!(f.daemon_heartbeats, vec!["probe|ping|3600".to_owned()]);
        assert_eq!(f.heartbeat, None);
        let f = parse_flags_inner(&args(&["--heartbeat", "30"])).expect("numeric hb");
        assert_eq!(f.heartbeat, Some(30));
    }
}
