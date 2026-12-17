//! Per-command-group flag structs for [`super::flags::Flags`] (C17):
//! `Flags` composes these groups instead of one ~79-field flat
//! struct. Field docs live with their fields.

use std::path::PathBuf;

#[derive(Debug, Default)]
/// Invocation-wide flags shared by every subcommand.
pub(crate) struct CommonFlags {
    pub(crate) positional: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) data_dir: Option<PathBuf>,
    /// Routing config TOML path (`--config` / `$PRIMECORTEX_CONFIG`).
    pub(crate) config: Option<PathBuf>,
    pub(crate) provider: Option<String>,
    /// Routing role for this invocation (`--role worker|planner|...`).
    pub(crate) role: Option<String>,
    pub(crate) format: Option<String>,
    pub(crate) fake: bool,
    pub(crate) online: bool,
    /// `--help`/`-h` requested for this subcommand (handler prints
    /// the subcommand usage; `main` intercepts before dispatch too).
    pub(crate) help: bool,
    pub(crate) acp: bool,
}

#[derive(Debug, Default)]
/// Agent-construction flags (effort, budgets, approval, learning).
pub(crate) struct AgentFlags {
    pub(crate) reasoning: Option<String>,
    /// Personality preset (`--personality NAME` / /personality).
    pub(crate) personality: Option<String>,
    /// Harness profile (`--profile rich|minimal|bash-only`, else
    /// `$PRIMECORTEX_PROFILE`, else `rich`). Raw string here;
    /// validated by [`profile_or_exit2`] on agent-building commands.
    pub(crate) profile: Option<String>,
    pub(crate) approve_all: bool,
    pub(crate) deny_gated: bool,
    /// Conservative auto-review approver opt-in (`--auto-review`
    /// or `PRIMECORTEX_AUTO_REVIEW=1` at agent build time).
    pub(crate) auto_review: bool,
    /// Self-Refine rounds (`--self-refine N`, core option; clamped 0..=8).
    pub(crate) self_refine: Option<usize>,
    /// Fresh-context review (`--review off|auto|on`, W6 T45);
    /// raw string, parsed by `ReviewMode::parse` (unknown =
    /// no opinion). Env `PRIMECORTEX_REVIEW`, routing-config /
    /// harness.json `review` keys below it.
    pub(crate) review: Option<String>,
    /// Feedback-reflection mode (`--feedback-reflection off|auto|on`);
    /// raw string, parsed by `FeedbackReflectionMode::parse`.
    pub(crate) feedback_reflection: Option<String>,
    /// Episodes mode (`--episodes off|auto|on`, W6 T57).
    pub(crate) episodes: Option<String>,
    /// Retrieved episodes per turn (`--episodes-k N`).
    pub(crate) episodes_k: Option<usize>,
    /// Recent-episode window R (`--episodes-recent N`, T58).
    pub(crate) episodes_recent: Option<usize>,
    /// Episode block token budget (`--episodes-tokens N`).
    pub(crate) episodes_tokens: Option<usize>,
    /// `run --feedback "<text>"` (T53): caller-supplied external
    /// feedback for the previous answer in a continued session.
    pub(crate) feedback: Option<String>,
    /// Review rounds (`--review-rounds N`, W6 T45; clamped 1..=2).
    /// Env `PRIMECORTEX_REVIEW_ROUNDS`, config `review_rounds`.
    pub(crate) review_rounds: Option<usize>,
    /// Learning opt-in (`--learning`): attaches reflections/profile/
    /// playbook/skills. Default off (T9); also via
    /// `PRIMECORTEX_LEARNING=1` or routing-config `learning = true`.
    pub(crate) learning: bool,
    /// MemGPT paging budget in estimated tokens (`--page-budget N`
    /// / `$PRIMECORTEX_PAGE_BUDGET`); `0`/unset = paging off.
    pub(crate) page_budget: Option<usize>,
    /// Compaction token budget (`--max-context-tokens`).
    pub(crate) max_context_tokens: Option<usize>,
    /// Per-call output cap (`--max-output-tokens N`; `0` =
    /// provider default; else `$PRIMECORTEX_MAX_OUTPUT_TOKENS` /
    /// routing-config `max_output_tokens` / core default 16384).
    pub(crate) max_output_tokens: Option<u32>,
    /// Newest messages kept verbatim by compaction (`--keep-recent`).
    pub(crate) keep_recent: Option<usize>,
    /// Delegation depth cap (`--delegation-depth N` for `web`, 1..=8).
    pub(crate) delegation_depth: Option<u8>,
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
}

#[derive(Debug, Default)]
/// Web server and gateway listener flags.
pub(crate) struct WebFlags {
    /// Web server port (`--port`, `primecortex web`).
    pub(crate) port: Option<u16>,
    /// Web server bind host (`--host`, `primecortex web`).
    pub(crate) host: Option<String>,
    /// Explicit no-auth override for a non-loopback `web` bind
    /// (`--insecure-no-auth`): the bind guard refuses to start
    /// without some auth method unless this is set.
    pub(crate) insecure_no_auth: bool,
    /// Gateway any-sender opt-in (`--allow-any-sender`): admits a `*`
    /// allowlist on discord/slack/whatsapp/nextcloud gateways.
    pub(crate) allow_any_sender: bool,
    /// Gateway remote-execution acknowledgement
    /// (`--i-understand-remote-exec`): required alongside gateway
    /// `--approve-all` so chat senders cannot silently get tool
    /// execution.
    pub(crate) i_understand_remote_exec: bool,
}

#[derive(Debug, Default)]
/// Bench/eval harness flags.
pub(crate) struct BenchFlags {
    /// Cross-harness probe for `bench` (`--external`): report foreign
    /// binaries as installed/not-installed (never spawns them here).
    pub(crate) external: bool,
    /// Neutral bench bank directory (`bench harness --bank DIR`).
    pub(crate) bank: Option<String>,
    /// Single bank task id (`bench serve-fixtures --task ID`).
    pub(crate) task: Option<String>,
    /// Fixture seed (`bench serve-fixtures --seed N`): drives the
    /// per-seed confirmation codes of declarative POST routes.
    pub(crate) seed: Option<u64>,
    /// Post-run workspace to score (`bench score --workspace DIR`).
    pub(crate) workspace: Option<String>,
    /// Comma-separated executed tool names (`bench score --tools`).
    pub(crate) tools: Option<String>,
    /// JSON output (`bench score --json`).
    pub(crate) json: bool,
    /// Guarded live bench mode (`bench harness --live`); refused
    /// without the explicit acknowledgement flag (see
    /// `primecortex_eval::harness_bench::resolve_mode`).
    pub(crate) live: bool,
    /// Live-mode acknowledgement (`--i-understand-cost`).
    pub(crate) i_understand_cost: bool,
    /// Repetitions per task (`bench harness --runs N`).
    pub(crate) runs: Option<usize>,
    /// Bench approval policy (`bench harness --approval auto|deny`,
    /// default `auto`); raw string, validated by the bench handler.
    pub(crate) approval: Option<String>,
    /// Optional live budget cap in USD (`--budget-usd`); unset =
    /// no cap (env `PRIMECORTEX_BENCH_BUDGET_USD` overrides).
    pub(crate) budget_usd: Option<f64>,
    /// Caller live prices (`--price-input-per-1m` /
    /// `--price-output-per-1m`); override the per-model price table.
    pub(crate) price_input_per_1m: Option<f64>,
    pub(crate) price_output_per_1m: Option<f64>,
    /// Spend ledger path (`bench harness --spend-file PATH`).
    pub(crate) spend_file: Option<String>,
    /// Probe-only `bench` (`--probe-only`): report foreign harnesses
    /// as installed/not-installed and exit 0 — no fake scenarios run.
    pub(crate) probe_only: bool,
}

#[derive(Debug, Default)]
/// Scheduler, ticker and wave flags.
pub(crate) struct ScheduleFlags {
    pub(crate) interval: Option<u64>,
    pub(crate) max_concurrent: Option<usize>,
    pub(crate) catch_up: Option<String>,
    /// Heartbeat interval for `schedule run` (`--heartbeat SECONDS`).
    pub(crate) heartbeat: Option<u64>,
    /// `--daemon-heartbeat "id|prompt|seconds"` (daemon start; repeatable).
    /// Separate from `heartbeat` (schedule-run seconds interval) so both
    /// wave-6 surfaces keep working: daemon specs vs ticker wake interval.
    pub(crate) daemon_heartbeats: Vec<String>,
    /// Wave child count for `primecortex wave "<prompt>" --agents N`.
    pub(crate) agents: Option<usize>,
    /// `--harness` (wave: force the spawned-wave path with bus display).
    pub(crate) harness: bool,
}

#[derive(Debug, Default)]
/// Per-command leftover flags (sessions, memory, skills, refine, audit).
pub(crate) struct CommandFlags {
    pub(crate) at: Option<usize>,
    pub(crate) limit: Option<usize>,
    pub(crate) kind: Option<String>,
    pub(crate) score: Option<f32>,
    pub(crate) save: bool,
    /// Vector recall for `memory recall` (`--vector`): mix cosine
    /// similarity into the hybrid score via the configured embedder.
    pub(crate) vector: bool,
    /// Voice output path (`--out`, `voice speak`).
    pub(crate) out: Option<String>,
    /// `--output FILE` (batch JSONL destination; `-` = stdout).
    pub(crate) output: Option<String>,
    /// Session id for `goal` subcommands (`--session ID`); for
    /// `run`, the existing session to continue (W6 T49).
    pub(crate) session: Option<String>,
    /// Continue the newest session for the cwd (`run --continue`,
    /// W6 T49).
    pub(crate) continue_session: bool,
    /// Latest-checkpoint rollback for `rollback` (`--latest`).
    pub(crate) latest: bool,
    /// Force flag for `memory reflect --force` (reflect even below
    /// the importance threshold).
    pub(crate) force: bool,
    /// Lesson scope filter (`memory lessons --scope GLOB`).
    pub(crate) scope: Option<String>,
    /// Delete validator-failing lessons (`memory lessons --prune-invalid`).
    pub(crate) prune_invalid: bool,
    /// List candidate lessons only (`memory lessons --candidates`).
    pub(crate) candidates: bool,
    /// List the rejected-lesson ledger (`memory lessons --rejected`).
    pub(crate) rejected: bool,
    /// Release one rejected-lesson ledger row by text hash
    /// (`memory lessons --release-rejected <hash>`, T52).
    pub(crate) release_rejected: Option<String>,
    /// Include cwd context files in `skills audit` (`--context`:
    /// AGENTS.md/SOUL.md/CLAUDE.md when present).
    pub(crate) context: bool,
    /// Action audit lookback window in days (`audit --days N`).
    pub(crate) days: Option<i64>,
    /// Export one session as OpenTelemetry OTLP JSON (`audit --otel ID`).
    pub(crate) otel: Option<String>,
    /// Custom endpoint base URL (`providers connect --base-url URL`).
    pub(crate) base_url: Option<String>,
    /// Output mode for `run` (`--mode text|json`, default `text`):
    /// raw string here; validated by `cmd_run` (unknown values
    /// exit 2 naming `--mode`).
    pub(crate) mode: Option<String>,
    /// `--focus TEXT` (refine: narrows the reflector's attention).
    pub(crate) focus: Option<String>,
    /// Raw transcript payload for `skills extract` (`--text`).
    pub(crate) text: Option<String>,
    /// Transcript file path for `skills extract` (`--file`).
    pub(crate) file: Option<String>,
}
