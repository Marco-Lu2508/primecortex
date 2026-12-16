//! The `primecortex --help` usage text (printed verbatim).

/// Extract the usage line for one subcommand from [`USAGE`].
///
/// Lines begin with two spaces; the command word(s) may be
/// `|`-alternatives (`repl|chat`, `serve|acp`, …). The first line
/// whose alternatives contain `command` wins (the `eval` line also
/// covers `bench`). Returns the line without the `usage:` prefix —
/// callers print `usage: <line>`.
#[must_use]
pub(crate) fn usage_for_command(command: &str) -> Option<&'static str> {
    let command = command.strip_prefix("--").unwrap_or(command);
    // Pass 1: the line's leading token names the command, possibly
    // as `|`-alternatives (`repl|chat`, `eval|bench`).
    for raw in USAGE.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("Env:") || line.starts_with("usage:") {
            continue;
        }
        let head = line.split_whitespace().next().unwrap_or("");
        if head.split('|').any(|alt| alt == command) {
            return Some(line);
        }
    }
    // Pass 2: packed heads (`eval|bench […]|serve […]|acp …`) — a
    // later top-level command follows a bracketed flag group. The
    // bracket requirement keeps subcommand words of single-command
    // lines (`mcp …|serve …`) from matching.
    for raw in USAGE.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("Env:") || line.starts_with("usage:") {
            continue;
        }
        let prefix: String = line
            .split_whitespace()
            .take(8)
            .collect::<Vec<_>>()
            .join(" ");
        let mut seen_bracket = false;
        for seg in prefix.split('|') {
            if seg.split_whitespace().next() == Some(command) && seen_bracket {
                return Some(line);
            }
            if seg.contains('[') {
                seen_bracket = true;
            }
        }
    }
    // Alias spellings whose USAGE line is led by a sibling command.
    if command == "bench" {
        return usage_for_command("eval");
    }
    if command == "talk" {
        return usage_for_command("nextcloud-talk");
    }
    if command == "onboard" {
        return usage_for_command("setup");
    }
    if command == "chat" {
        return usage_for_command("repl");
    }
    if command == "team-sync" {
        return usage_for_command("team");
    }
    if command == "connect" {
        return usage_for_command("providers");
    }
    None
}

/// Extract the usage line for a full command path (`command` plus
/// its leading subcommand words in `args`).
///
/// Longest-prefix match against [`USAGE`] lines: `bench harness`
/// and `bench harness report` have their own lines, and a first
/// `--flag` in `args` may refine the match further (`eval bench
/// --skill` picks the A/B-producer line). Paths without a
/// dedicated nested line (`sessions list`, `goal show`, …) fall
/// back to [`usage_for_command`] for the top-level command.
#[must_use]
pub(crate) fn usage_for_path(command: &str, args: &[String]) -> Option<&'static str> {
    fn line_with_prefix(prefix: &str) -> Option<&'static str> {
        USAGE.lines().map(str::trim).find(|line| {
            // FIXED (T50): the old code sliced `line[prefix.len()..]`
            // *before* the `starts_with` check (short-circuit order),
            // so a line shorter than `prefix` panicked. Strip first.
            let tail = line.strip_prefix(prefix).unwrap_or("");
            line.starts_with(prefix) && tail.chars().next().is_some_and(|c| c == ' ' || c == '|')
        })
    }
    let mut words: Vec<&str> = vec![command];
    words.extend(
        args.iter()
            .take_while(|a| !a.starts_with('-'))
            .map(String::as_str),
    );
    if let Some(flag) = args.iter().find(|a| a.starts_with("--")) {
        let extended = format!("{} {flag}", words.join(" "));
        if let Some(line) = line_with_prefix(&extended) {
            return Some(line);
        }
    }
    for len in (2..=words.len()).rev() {
        if let Some(line) = line_with_prefix(&words[..len].join(" ")) {
            return Some(line);
        }
    }
    usage_for_command(command)
}

pub(crate) const USAGE: &str = "usage: primecortex <command> [options]\n\
  run \"<prompt>\" [--cwd DIR] [--model M] [--reasoning E] [--role R] [--config FILE] [--profile rich|smart|minimal|bash-only|plan] [--mode text|json] [--session <id>|--continue] [--max-context-tokens N] [--max-output-tokens N] [--keep-recent N] [--approve-all|--deny-gated] [--auto-review] [--review off|auto|on] [--review-rounds N] [--data-dir DIR] [--fake] [--autonomous --max-turns N --max-tokens N --max-seconds N --gate-cmd CMD]   (--session continues that session non-interactively (unknown id exits 2); --continue uses the newest session for the cwd; the JSON done line reports the continued id; help: --help/-h before the prompt prints usage and runs nothing; after the prompt -h is prompt text; use -- -h for a literal \"-h\" prompt)\n\
  repl|chat [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--profile rich|smart|minimal|bash-only|plan] [--max-context-tokens N] [--data-dir DIR]   (alias: sessions resume <id>)\n\
  tui [<session-id>] [--cwd DIR] [--model M] [--role R] [--config FILE] [--max-context-tokens N] [--data-dir DIR] [--approve-all|--deny-gated] [--fake]   (needs a TTY)\n\
  team|team-sync status|share \"<title>\" \"<body>\" [--topic T] [--tags a,b]|recall|search \"<q>\"|sync|config [--author A] [--hub URL] [--peers U1,U2] [--token T]\n\
  inbox list|push \"<title>\" \"<body>\" [--priority info|warn|urgent]|read-all\n\
  connectors list|search \"<q>\"|test <plugin_id>\n\
  version|--version|-V\n\
  sessions list|show <id>|resume <id>|fork <id> [--at N]|delete <id>|purge <id> --with-ledger|export <id> [--format md|jsonl|transcript-json]|grep \"<query>\" [--limit N] [--role user|assistant|system|tool]|tree [--max-depth N]|ledger <id> [--limit N]|verify <id>|replay <id> [--limit N]\n\
  models [--provider …] [--model M]\n\
  providers list|catalog|connect <id> [--base-url URL] [--model M]|connect-custom <slug> <base_url> [api_key] [--model M]|use <id> [--model M]|remove <id>   (alias: `connect <id>`)\n\
  doctor [--online] [--data-dir DIR] [--learning]\n\
  voice status|speak \"<text>\" [--out PATH]   (STT/TTS configuration probe; no model calls)\n\
  setup|onboard [--data-dir DIR]                 (guided 4-step setup wizard: provider, GitHub, MCP presets, theme)\n\
  github status|connect [PAT]|disconnect         (connect GitHub token + Official Remote GitHub MCP)\n\
  mcp list|catalog|install|add|remove|tools|serve|resources <server> [uri] (manage MCP servers in <data-dir>/mcp.toml or expose built-ins over stdio)\n\
  memory recall \"<query>\" [--limit N]|add [--kind fact|preference|lesson|procedure|insight] \"<text>\"|lessons [--scope GLOB] [--json] [--limit N] [--force] [--prune-invalid]|episodes [--json] [--limit N]|list|link <from-id> <relation> <to-id>|unlink <from-id> <relation> <to-id>|edges <id>|embed|reflect [--force]|insight add|edit|upvote|downvote <id>\n\
  reflect list [--session ID]|show <n>   (episodic reflection buffer, newest first; positional = session id or --session)\n\
  learning report [--data-dir DIR] [--json]   (holdout arms + report/decision + injection stats from the stores; read-only)\n\
  learning verdict --session <id> (--passed|--failed|--outcome unknown) [--steps N] [--feedback TEXT|--feedback-file PATH] [--needs-reflection] [--feedback-reflection off|auto|on] [--data-dir DIR]   (record an external outcome + feedback; attributes it and reflects once — second call is a no-op)\n\
  playbook list|show <id>|prune|curate   (ACE evolving playbook: heading/bullet/helpful/harmful; curate = curator cycle over fresh lessons)\n\
  skills list|catalog|create <name> \"<desc>\"|install <name|path>|remove <name>|select \"<prompt>\"|promote <name> --run <eval-run-id> [--force] (verified only from a LIVE run bound to this skill's current SKILL.md bytes with arm B >=0.7 and > arm A; or --score E --force-unverified as the only bypass, writes unverified: true; manual scores never promote verified)|show <name>|extract <name> [--text TEXT|--file PATH]|audit [<name>|all] [--context] (extract writes one inactive candidate and never overwrites an active skill; promote is eval-gated + audit-gated; audit = heuristic prose-malware scan of front-matter + body, exit 1 on high finding)\n\
  teams list|add \"<name>\" \"<desc>\" \"<role1:prompt1,role2:prompt2>\"|run \"<name>\" \"<goal>\" [--data-dir DIR] [--fake]\n\
  routines list|add-webhook \"<id>\" \"<secret-env>\" \"<prompt>\"|add-digest \"<id>\" \"<topic>\" \"<prompt>\" [--data-dir DIR]\n\
  plugins list|catalog|install <name|path>|enable <name>|disable <name>|remove <name>|init \"<name>\" \"<desc>\" [--data-dir DIR]\n\
  audit [--days=90] [--limit=50] [--otel=SESSION_ID] [--data-dir DIR]   (90-day action recording + OTLP JSON export)\n\
  trust [PATH] [--list] [--data-dir DIR]   (trust a workspace: its .primecortex/hooks.toml may load; untrusted workspaces load hooks never and rules tighten-only)\n\
  untrust [PATH] [--data-dir DIR]   (remove a workspace from the trust store)\n\
  auth hash|hash-password [PASSWORD]   (print a PBKDF2-HMAC-SHA256 hash for PRIMECORTEX_ADMIN_PASSWORD_HASH)\n\
  handoff send -m \"<text>\" [--session ID]|list|get <id>|daemon [--data-dir DIR]\n\
  oauth list|status|start|login <provider> [--code CODE]|logout <provider> [--data-dir DIR]   (providers: openai-codex|anthropic|google|kiro)\n\
  vault status|search \"<query>\"|log|sync [--data-dir DIR]   (vault dir: $PRIMECORTEX_VAULT_DIR or <data-dir>/vault)\n\
  a2a card [base-url]|discover <base-url>\n\
  schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--max-concurrent N] [--catch-up skip|once|catch-up] [--heartbeat SECONDS] [--approve-all|--deny-gated] [--data-dir DIR] [--fake]\
    wave <label=goal> [<label=goal> …] [--fake] [--cwd DIR] [--data-dir DIR]   (parallel subagents; bus transcript printed)\n\
  batch <prompts-file> [--output FILE|-] [--max-concurrent N] [--fake] [--cwd DIR] [--data-dir DIR]   (one prompt per line → JSONL)\n\
  daemon start|status|stop|attach|run [--data-dir DIR] [--interval SECONDS] [--daemon-heartbeat \"id|prompt|seconds\"]   (detached keep-alive; no systemd)\n\
  harness list|show <kind> [key]|rollback <audit-id>|audit [--data-dir DIR]   (continual harness CRUD over the unified stores — skills live in <data>/skills; base prompt immutable)\n\
  refine [--focus TEXT] [--apply] [--no-gate] [--fake] [--cwd DIR] [--data-dir DIR]   (two-phase harness refinement: plan over a harness snapshot, plan-only by default; --apply runs the real eval gate and applies; PRIMECORTEX_REFINE_GATE=0 disables the gate)\n\
  schedule list|next|add \"<label>\" \"<cron>\" \"<zone>\" \"<prompt>\"|run [--interval SECONDS] [--max-concurrent N] [--catch-up skip|once|catch-up] [--heartbeat SECONDS] [--approve-all|--deny-gated] [--data-dir DIR] [--fake]\n\
  goal \"<text>\" [--session ID]|goal show [--session ID]|goal clear [--session ID]   (durable autonomy goal + goal turn)\n\
  wave \"<prompt>\" [--agents N] [--cwd DIR] [--data-dir DIR] [--fake] [--profile rich|minimal|bash-only|plan]   (parallel subagent wave, JSON outcomes; Ctrl-C cancels)\n\
  rollback [--session ID] [--latest|<checkpoint-id>] [--cwd DIR]   (list/restore filesystem checkpoints)\n\
  eval|bench [--external] [--probe-only]|serve [--acp] [...flags]|acp [...flags]   (ACP stdio server; Dirigent launches `serve --acp`; bench --probe-only reports installed/not-installed per harness and exits 0)\n\
  bench harness [--bank DIR] [--out DIR] [--fake|--live --i-understand-cost --runs N [--budget-usd USD] [--price-input-per-1m USD --price-output-per-1m USD] [--spend-file PATH]] [--approval auto|deny] [--model M] [--provider P] [--learning]   (neutral task bank; default offline fake; live prints a cost estimate first and refuses without --live --i-understand-cost; optional --budget-usd cap, no default cap; --approval auto approves gated tools in the throwaway workspace, default auto; --learning runs the family/instance persist-vs-fresh learning track, one pass per instance)\n\
  bench serve-fixtures --bank DIR --task ID [--port N] [--seed N]   (serve one bank task's site/ on 127.0.0.1 for either bench arm; prints url=…; stop with Ctrl-C)\n\
  bench score --bank DIR --task ID --workspace DIR [--seed N] [--tools a,b,c] [--json]   (score an existing post-run workspace with the runner's checks (temp copy, pristine-restored); exit 0 when scored, 2 on usage error)\n\
  bench harness report [--bank DIR] [--out DIR]   (render cross-harness markdown from a results dir's *.jsonl)\n\
  eval bench [--held-out] [--profile rich|minimal|bash-only|plan] [--json] [--fake]   (artifact-state bench rig v2: fresh temp workspace per scenario, file-state checks only; default train split only, --held-out adds heldout reported separately; profiles filter the scenario toolset; unknown profile exits 2)\n\
  eval bench --skill <name> [--held-out] [--profile rich|minimal|bash-only|plan] [--fake]   (skill A/B promotion evidence: arm A no skills vs arm B only this skill over the bench tasks the registry selects for it, same provider; records one run bound to the skill name + sha256 of its current SKILL.md bytes + arm means + task ids under eval-runs/; kind from the provider slug (fake/echo = contract, else live); prints n/A/B, no significance test yet; no applicable task = nothing recorded)\n\
  eval bench --pilot [--pilot-tasks N] [--pilot-seeds N] [--pilot-budget-tokens N] [--pilot-out PATH] [--pilot-keep] [--pilot-keep-report PATH] [--pilot-trace] [--pilot-oracle] [--model M] [--provider P] [--fake]   (paired learning proof: per-family train phase in ReadWrite, frozen lesson store, arms off/placebo/frozen over test tasks; hard total token budget (0=unlimited+warning), stall shadow enforced; writes JSONL records to --pilot-out (default pilot-records.jsonl) + pilot-report.json next to it; exit 2 on budget_exceeded; --screen instead screens hidden-checker variants of the test split (off x3 + oracle x2, no train phase) and prints the ScreenReport JSON to stdout + screen-report.json next to --pilot-out; --pilot-keep instead runs only the hidden tasks kept in the screening report (default ./screen-report.json, override --pilot-keep-report; missing report = honest error before any run) and seeds the placebo arm with forced, token-matched foreign lessons; --pilot-trace instead runs only arms off/frozen/trace (one top-1 verified-episode excerpt lesson per family, collected in-memory during the train phase, no persisted traces) and --pilot-oracle adds the oracle arm)\n\
  telegram [--fake] [--data-dir DIR] [--cwd DIR] [--model M] [--approve-all --i-understand-remote-exec]   (Telegram bot gateway: long-poll getUpdates, mandatory PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS allowlist, token only from PRIMECORTEX_TELEGRAM_BOT_TOKEN; Ctrl-C stops)\n\
  discord [--data-dir DIR] [--cwd DIR] [--model M] [--approve-all --i-understand-remote-exec] [--allow-any-sender]   (Discord Gateway v10 WebSocket + REST adapter; PRIMECORTEX_DISCORD_BOT_TOKEN, PRIMECORTEX_DISCORD_ALLOWED_CHANNELS, optional PRIMECORTEX_DISCORD_ALLOWED_USERS)\n\
  slack [--host H] [--port 8766] [--data-dir DIR] [--cwd DIR] [--allow-any-sender]   (Slack Events API HTTP webhook + chat.postMessage, ±300s replay window; PRIMECORTEX_SLACK_BOT_TOKEN, PRIMECORTEX_SLACK_SIGNING_SECRET, PRIMECORTEX_SLACK_ALLOWED_CHANNELS, optional PRIMECORTEX_SLACK_ALLOWED_USERS)\n\
  whatsapp [--host H] [--port 8767] [--data-dir DIR] [--cwd DIR] [--allow-any-sender]   (Meta WhatsApp Cloud API webhook; app secret PRIMECORTEX_WHATSAPP_APP_SECRET mandatory, PRIMECORTEX_WHATSAPP_TOKEN, PRIMECORTEX_WHATSAPP_PHONE_ID, PRIMECORTEX_WHATSAPP_VERIFY_TOKEN, PRIMECORTEX_WHATSAPP_ALLOWED_NUMBERS)\n\
  web [--host H] [--port 8765] [--data-dir DIR] [--cwd DIR] [--fake]   (loopback web UI/API server)\n\
  nextcloud-talk [--host H] [--port 8768] [--data-dir DIR] [--cwd DIR] [--allow-any-sender]   (Nextcloud Talk OCS gateway; PRIMECORTEX_NEXTCLOUD_URL, _ALLOWED_ROOMS, _ALLOWED_USERS)\n\
Env: PRIMECORTEX_BASE_URL, PRIMECORTEX_API_KEY, PRIMECORTEX_MODEL, PRIMECORTEX_PROVIDER, PRIMECORTEX_REASONING, PRIMECORTEX_DATA_DIR, PRIMECORTEX_CONFIG, PRIMECORTEX_ROLE, PRIMECORTEX_MAX_CONTEXT_TOKENS, PRIMECORTEX_MAX_OUTPUT_TOKENS (per-call output cap; 0/none = provider default; default 16384), PRIMECORTEX_KEEP_RECENT, PRIMECORTEX_EMBEDDER, PRIMECORTEX_EMBEDDING_MODEL, PRIMECORTEX_PERSONALITY, PRIMECORTEX_PERSONALITY_FILE, PRIMECORTEX_LEARNING (1=on, 0=off; default off — --learning or config learning=true also opt in), PRIMECORTEX_EFFECT_LEDGER (0=off), PRIMECORTEX_PAGE_BUDGET, PRIMECORTEX_AUTO_REVIEW (1=on), PRIMECORTEX_PROFILE (smart|rich|minimal|bash-only|plan), PRIMECORTEX_SANDBOX_BACKEND (local|docker|bwrap|remote), PRIMECORTEX_IMAGE_BASE_URL, PRIMECORTEX_AUDIO_BASE_URL, PRIMECORTEX_TELEGRAM_BOT_TOKEN, PRIMECORTEX_TELEGRAM_ALLOWED_CHAT_IDS, PRIMECORTEX_TELEGRAM_API_BASE, PRIMECORTEX_TRANSCRIPT_MEDIA (strip|keep; default strip for file-backed session stores — media bytes replaced by placeholders at rest), PRIMECORTEX_TRIFECTA=off|confirm|block (lethal-trifecta egress policy; --approve-all is explicit riskier opt-in), PRIMECORTEX_BENCH_BUDGET_USD (optional bench harness live budget cap; unset = no cap), AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION";

#[cfg(test)]
mod usage_tests {
    use super::{usage_for_command, usage_for_path};

    #[test]
    fn usage_lookup_finds_subcommand_lines() {
        let run = usage_for_command("run").expect("run line");
        assert!(run.starts_with("run "), "{run}");
        assert!(
            usage_for_command("repl")
                .expect("repl")
                .starts_with("repl|chat")
        );
        assert!(
            usage_for_command("chat")
                .expect("chat alias")
                .starts_with("repl|chat")
        );
        assert!(usage_for_command("web").expect("web").contains("[--port"));
        assert!(usage_for_command("serve").expect("serve").contains("--acp"));
        assert!(usage_for_command("acp").expect("acp").contains("--acp"));
        assert!(usage_for_command("bogus-command").is_none());
    }

    #[test]
    fn usage_lookup_by_path_finds_nested_lines() {
        let owned = |v: &[&str]| v.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let bench_harness =
            usage_for_path("bench", &owned(&["harness", "--help"])).expect("bench harness");
        assert!(
            bench_harness.starts_with("bench harness [--bank"),
            "{bench_harness}"
        );
        let report = usage_for_path("bench", &owned(&["harness", "report", "-h"]))
            .expect("bench harness report");
        assert!(report.starts_with("bench harness report"), "{report}");
        let serve_fixtures =
            usage_for_path("bench", &owned(&["serve-fixtures", "--help"])).expect("fixtures");
        assert!(
            serve_fixtures.starts_with("bench serve-fixtures"),
            "{serve_fixtures}"
        );
        let skill = usage_for_path("eval", &owned(&["bench", "--skill", "--help"]))
            .expect("eval bench --skill");
        assert!(skill.starts_with("eval bench --skill"), "{skill}");
        let sessions =
            usage_for_path("sessions", &owned(&["list", "--help"])).expect("sessions list");
        assert!(sessions.starts_with("sessions list"), "{sessions}");
        // Commands that had no dedicated line before T43.
        for (cmd, needle) in [
            ("auth", "auth hash"),
            ("handoff", "handoff send"),
            ("oauth", "oauth list"),
            ("vault", "vault status"),
            ("a2a", "a2a card"),
        ] {
            let line = usage_for_path(cmd, &owned(&["--help"])).expect(cmd);
            assert!(line.starts_with(needle), "{cmd}: {line}");
        }
    }
}
