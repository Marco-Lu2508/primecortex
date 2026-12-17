//! Strict flag validation + per-command positional contracts for
//! the hand-rolled parser in [`super::flags`] (T8B/C12).
//!
//! Kept separate so `flags.rs` stays focused on the token loop:
//! this module owns the value pre-scan (missing/invalid numeric
//! values are errors naming the flag), the positional-count table,
//! and the `main` pre-dispatch gate (`<cmd> --help`, exit-2
//! validation).

use super::flags::{Flags, parse_flags_inner};

/// Value-taking flag names (space and `=` forms) for the strict
/// pre-scan in [`parse_flags_inner`].
pub(crate) const VALUE_FLAGS: &[&str] = &[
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
    "review",
    "feedback",
    "feedback-reflection",
    "episodes",
    "episodes-k",
    "episodes-tokens",
    "episodes-recent",
    "feedback-file",
    "review-rounds",
    "delegation-depth",
    "config",
    "max-context-tokens",
    "max-output-tokens",
    "keep-recent",
    "heartbeat",
    "agents",
    "page-budget",
    "personality",
    "profile",
    "mode",
    "session",
    "days",
    "otel",
    "base-url",
    "max-turns",
    "max-tokens",
    "max-seconds",
    "gate-cmd",
    "output",
    "bank",
    "task",
    "seed",
    "workspace",
    "tools",
    "runs",
    "approval",
    "budget-usd",
    "price-input-per-1m",
    "price-output-per-1m",
    "spend-file",
    "focus",
    "text",
    "file",
    "daemon-heartbeat",
    "scope",
    "release-rejected",
    "steps",
    "outcome",
];

/// Boolean flag names for the strict pre-scan.
pub(crate) const BOOL_FLAGS: &[&str] = &[
    "acp",
    "latest",
    "force",
    "external",
    "probe-only",
    "approve-all",
    "auto-review",
    "deny-gated",
    "vector",
    "fake",
    "online",
    "save",
    "autonomous",
    "harness",
    "context",
    "prune-invalid",
    "needs-reflection",
    "candidates",
    "rejected",
    "allow-any-sender",
    "i-understand-remote-exec",
    "i-understand-cost",
    "live",
    "insecure-no-auth",
    "learning",
    "json",
    "passed",
    "failed",
    "help",
    "continue",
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
pub(crate) fn validate_flag_values(args: &[String]) -> anyhow::Result<()> {
    fn check_numeric(flag: &str, value: &str) -> anyhow::Result<()> {
        let bad =
            |want: &str| anyhow::anyhow!("invalid value for {flag}: {value:?} (expected {want})");
        match flag {
            "--at"
            | "--limit"
            | "--steps"
            | "--episodes-k"
            | "--episodes-tokens"
            | "--episodes-recent"
            | "--max-concurrent"
            | "--self-refine"
            | "--review-rounds"
            | "--max-context-tokens"
            | "--max-output-tokens"
            | "--keep-recent"
            | "--agents"
            | "--page-budget"
            | "--runs"
            | "--max-turns" => {
                value
                    .parse::<usize>()
                    .map_err(|_| bad("a non-negative integer"))?;
            }
            "--interval" | "--max-tokens" | "--max-seconds" | "--seed" => {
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
                // Finite only: NaN/inf parse as f32 but every
                // comparison against them is false (C12 audit).
                let parsed: f32 = value.parse().map_err(|_| bad("a number"))?;
                if !parsed.is_finite() {
                    return Err(bad("a finite number"));
                }
            }
            "--budget-usd" | "--price-input-per-1m" | "--price-output-per-1m" => {
                // Money values must be finite and non-negative: `NaN`
                // parses as f64 but every `spend > budget` comparison
                // is false, silently uncapping a live bench.
                let parsed: f64 = value.parse().map_err(|_| bad("a number"))?;
                if !parsed.is_finite() || parsed < 0.0 {
                    return Err(bad("a finite, non-negative number"));
                }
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
            // An empty explicit data dir would silently store state
            // in the cwd (CLI-29); reject it at validation.
            if name == "data-dir" && value.is_empty() {
                anyhow::bail!("flag {flag} requires a non-empty value");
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
                if name == "data-dir" && value.is_empty() {
                    anyhow::bail!("flag {flag} requires a non-empty value");
                }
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

/// Validate `flags.common.positional` against [`positional_bounds`].
/// On mismatch the error names the command and carries its usage
/// line (when [`super::usage::usage_for_command`] has one).
pub(crate) fn validate_positional_count(command: &str, flags: &Flags) -> anyhow::Result<()> {
    let Some((min, max)) = positional_bounds(command) else {
        return Ok(());
    };
    let got = flags.common.positional.len();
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

/// Whether `args` request help for `command` (T43): a `--help`
/// or `-h` token anywhere before a `--` separator. The one
/// exception is `run` (CLI-35): there the shared parser decides
/// — help only when it saw a help token AND no prompt positional,
/// so `run "say hello" -h` still runs the turn while `run
/// --help` (before any prompt) prints usage. A help token the
/// parser consumed as a flag value (`run --model --help`) is a
/// usage error downstream, not help.
fn help_requested(command: &str, args: &[String]) -> bool {
    if command == "run" {
        return matches!(
            parse_flags_inner(args),
            Ok(f) if f.common.help && f.common.positional.is_empty()
        );
    }
    args.iter()
        .take_while(|a| a.as_str() != "--")
        .any(|a| a == "--help" || a == "-h")
}

/// Pre-dispatch CLI gate called from `main` before the command match:
///
/// - `<cmd> --help`/`-h` anywhere before a `--` prints that
///   command path's usage line and exits 0 (see
///   [`help_requested`]); `help <path>...` does the same.
/// - Commands in [`positional_bounds`] get a strict [`parse_flags_inner`]
///   pass here so invalid flags/values and wrong positional counts
///   exit 2 with the subcommand usage before any handler runs.
///   All other commands keep their existing handler-side parsing
///   (which now also exits 2 via [`parse_flags`]).
pub(crate) fn pre_dispatch(command: &str, args: &[String]) {
    // `primecortex help <cmd>` / `primecortex --help <cmd>` -> that
    // subcommand's usage; an unknown topic is a usage error (exit 2),
    // never the full usage at exit 0 (CLI-35).
    if matches!(command, "help" | "--help" | "-h")
        && let Some(target) = args.first()
        && !target.starts_with('-')
    {
        match super::usage::usage_for_path(target, &args[1..]) {
            Some(line) => {
                println!("usage: {line}");
                std::process::exit(0);
            }
            None => {
                eprintln!("unknown help topic: {target}");
                eprintln!("usage: primecortex help <command>");
                std::process::exit(2);
            }
        }
    }
    // `<cmd> --help` / `-h` anywhere before a `--` separator
    // prints that command path's usage and exits 0 before any
    // handler runs — so no file, store, server, browser or model
    // is touched (T43; `run` keeps the CLI-35 prompt exception
    // in `help_requested`).
    if help_requested(command, args) {
        match super::usage::usage_for_path(command, args) {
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
    fn prune_invalid_flag_parses() {
        let flags = parse_flags_inner(&args(&["lessons", "--prune-invalid"])).expect("parse");
        assert!(flags.cmd.prune_invalid);
        let flags = parse_flags_inner(&args(&["lessons"])).expect("parse");
        assert!(!flags.cmd.prune_invalid);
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
    fn seed_and_money_values_must_be_finite_non_negative() {
        // CLI-12: `--seed` is a u64; junk silently became seed 0.
        let err = parse_flags_inner(&args(&["--seed", "abc"])).expect_err("seed junk");
        assert!(err.to_string().contains("--seed"), "{err}");
        let err = parse_flags_inner(&args(&["--seed=-1"])).expect_err("seed negative");
        assert!(err.to_string().contains("--seed"), "{err}");
        // Money flags: NaN/inf/negative must not pass (NaN would
        // silently uncap `spend > budget` comparisons).
        for bad_value in ["nan", "inf", "-5"] {
            let err =
                parse_flags_inner(&args(&["--budget-usd", bad_value])).expect_err("budget junk");
            assert!(err.to_string().contains("--budget-usd"), "{err}");
            let err = parse_flags_inner(&args(&["--price-input-per-1m", bad_value]))
                .expect_err("price junk");
            assert!(err.to_string().contains("--price-input-per-1m"), "{err}");
        }
        let f = parse_flags_inner(&args(&["--seed", "42", "--budget-usd", "1.5"]))
            .expect("valid seed+budget");
        assert_eq!(f.bench.seed, Some(42));
        assert_eq!(f.bench.budget_usd, Some(1.5));
    }

    #[test]
    fn score_values_must_be_finite() {
        // C12 audit (T40-A): `--score nan` parses as f32 but every
        // comparison against it is false; reject like the money flags.
        for bad_value in ["nan", "inf", "-inf"] {
            let err = parse_flags_inner(&args(&["--score", bad_value])).expect_err("score junk");
            assert!(err.to_string().contains("--score"), "{err}");
        }
        let f = parse_flags_inner(&args(&["--score", "0.5"])).expect("valid score");
        assert_eq!(f.cmd.score, Some(0.5));
    }

    #[test]
    fn empty_data_dir_is_rejected() {
        // CLI-29: an empty explicit data dir stores in the cwd.
        let err = parse_flags_inner(&args(&["--data-dir="])).expect_err("empty eq");
        assert!(err.to_string().contains("--data-dir"), "{err}");
        let err = parse_flags_inner(&args(&["--data-dir", ""])).expect_err("empty sep");
        assert!(err.to_string().contains("--data-dir"), "{err}");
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
        assert!(f.common.acp);
        let f = parse_flags_inner(&args(&["--fake", "say ready"])).expect("run fake");
        assert!(f.common.fake);
        // --approval takes a value in both spellings (bench harness).
        let approval = parse_flags_inner(&args(&["--approval", "deny"])).expect("approval deny");
        assert_eq!(approval.bench.approval.as_deref(), Some("deny"));
        let approval = parse_flags_inner(&args(&["--approval=auto"])).expect("approval=auto");
        assert_eq!(approval.bench.approval.as_deref(), Some("auto"));
        assert!(parse_flags_inner(&args(&["--approval"])).is_err());
        assert_eq!(f.common.positional, vec!["say ready".to_owned()]);
        let f = parse_flags_inner(&args(&["--port=8765", "--host", "127.0.0.1"])).expect("web");
        assert_eq!(f.web.port, Some(8765));
        let f = parse_flags_inner(&args(&["--", "--help"])).expect("separator");
        assert_eq!(f.common.positional, vec!["--help".to_owned()]);
        let f = parse_flags_inner(&args(&["--allow-any-sender"])).expect("any sender");
        assert!(f.web.allow_any_sender);
        // Legacy `daemon start --heartbeat "id|prompt|secs"` routes
        // to daemon_heartbeats; numeric stays the interval.
        let f = parse_flags_inner(&args(&["--heartbeat", "probe|ping|3600"])).expect("legacy hb");
        assert_eq!(
            f.schedule.daemon_heartbeats,
            vec!["probe|ping|3600".to_owned()]
        );
        assert_eq!(f.schedule.heartbeat, None);
        let f = parse_flags_inner(&args(&["--heartbeat", "30"])).expect("numeric hb");
        assert_eq!(f.schedule.heartbeat, Some(30));
    }
}
