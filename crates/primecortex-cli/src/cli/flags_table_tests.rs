//! Strict-flag-table consistency test (W2 integration item 1):
//! every `"--name"` literal in the shared parser and in the
//! pre-scanned command handlers must be in the strict tables
//! (`flags_strict::VALUE_FLAGS`/`BOOL_FLAGS`), every table entry
//! must be parsed by `cli/flags.rs`, and every command named in
//! `cli/usage.rs` must resolve to a usage line.
//!
//! "Pre-scanned" = commands in `flags_strict::positional_bounds`
//! (the `pre_dispatch` gate runs the strict parser on them before
//! dispatch): run/wave/repl/chat/tui/models/batch/web/gateways/
//! doctor/setup(via mcp.rs)/serve/acp. Subcommands that peel their
//! own local flags before `parse_flags` (eval bench, sessions,
//! refine, learning, skills, handoff, trust, team/inbox/mcp/github
//! locals) are NOT pre-scanned; their flags are the commented
//! exemptions below, not table entries.

use super::flags::{parse_flags, parse_flags_inner, peel_local_flags};
use super::flags_strict::{BOOL_FLAGS, VALUE_FLAGS};
use super::usage::{USAGE, usage_for_command};
use std::collections::BTreeSet;

/// Handler files of the pre-scanned commands (sources read whole;
/// test modules truncated at the first `#[cfg(test)]`).
const PRE_SCANNED_SOURCES: &[(&str, &str)] = &[
    ("commands/run.rs", include_str!("../commands/run.rs")),
    ("commands/wave.rs", include_str!("../commands/wave.rs")),
    ("commands/repl.rs", include_str!("../commands/repl.rs")),
    ("commands/tui.rs", include_str!("../commands/tui.rs")),
    ("commands/batch.rs", include_str!("../commands/batch.rs")),
    ("commands/web.rs", include_str!("../commands/web.rs")),
    (
        "commands/gateways.rs",
        include_str!("../commands/gateways.rs"),
    ),
    ("commands/doctor.rs", include_str!("../commands/doctor.rs")),
    ("commands/acp.rs", include_str!("../commands/acp.rs")),
    // `setup`/`onboard` handlers live in mcp.rs alongside the
    // non-pre-scanned `mcp`/`github` subcommands (exemptions below).
    ("commands/mcp.rs", include_str!("../commands/mcp.rs")),
];

/// `"--name"` literals that are legitimately absent from the
/// strict tables, with the reason each is exempt. An exemption
/// that stops matching any scanned source fails the test (stale
/// exemptions are drift too).
const EXEMPTIONS: &[(&str, &str)] = &[
    // `handoff` (in gateways.rs) is not a positional-bounds command;
    // it peels `-m`/`--message` itself before `parse_flags`.
    ("message", "handoff subcommand peels --message itself"),
    // `mcp install|add` / `github connect` subcommands in mcp.rs
    // peel these before `parse_flags` (see `peel_local_flags`).
    ("direct", "mcp/github subcommands peel --direct"),
    ("deferred", "mcp add peels --deferred"),
    // `--token`/`--auth` (mcp install/add) are scanned dynamically
    // by `scan_local_token` (bare names, flag built as `--{name}`),
    // so no `"--token"`/`"--auth"` literals remain to exempt.
];

/// Flag names (without `--`) appearing as `"--name"` or
/// `"--name=..."` literals in `src` (test modules excluded).
fn flag_literals(src: &str) -> BTreeSet<String> {
    let src = src.split("#[cfg(test)]").next().unwrap_or(src);
    let bytes = src.as_bytes();
    let mut out = BTreeSet::new();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == b'"' && bytes[i + 1] == b'-' && bytes[i + 2] == b'-' {
            let start = i + 3;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_lowercase()
                    || bytes[end].is_ascii_digit()
                    || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > start && end < bytes.len() && (bytes[end] == b'"' || bytes[end] == b'=') {
                // SAFETY-UTF8: `start`/`end` delimit an ASCII-only run
                // (`[a-z0-9-]`) in `src` (byte scan above).
                #[allow(clippy::string_slice)]
                out.insert(src[start..end].to_owned());
            }
            i = end.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

fn table_names() -> BTreeSet<&'static str> {
    VALUE_FLAGS
        .iter()
        .chain(BOOL_FLAGS.iter())
        .copied()
        .collect()
}

#[test]
fn every_scanned_flag_literal_is_in_the_tables_or_exempt() {
    let table = table_names();
    let exempt: BTreeSet<&str> = EXEMPTIONS.iter().map(|(name, _)| *name).collect();
    let mut seen_exempt: BTreeSet<String> = BTreeSet::new();
    let mut failures: Vec<String> = Vec::new();
    for (file, src) in PRE_SCANNED_SOURCES {
        for name in flag_literals(src) {
            if exempt.contains(name.as_str()) {
                seen_exempt.insert(name.clone());
            } else if !table.contains(name.as_str()) {
                failures.push(format!(
                    "{file}: \"--{name}\" is neither in VALUE_FLAGS/BOOL_FLAGS \
                     nor in the EXEMPTIONS list"
                ));
            }
        }
    }
    for (name, reason) in EXEMPTIONS {
        assert!(
            seen_exempt.contains(*name),
            "stale exemption --{name} ({reason}): no scanned source uses it"
        );
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn every_table_entry_is_parsed_by_flags_rs() {
    let parsed = flag_literals(include_str!("flags.rs"));
    let unparsed: Vec<&str> = table_names()
        .into_iter()
        .filter(|name| !parsed.contains(*name))
        .collect();
    assert!(
        unparsed.is_empty(),
        "table entries nobody parses in cli/flags.rs: {unparsed:?}"
    );
}

#[test]
fn insecure_no_auth_parses_as_a_bool_flag() {
    let flags = parse_flags(&["--insecure-no-auth".to_owned()]).expect("parse");
    assert!(flags.web.insecure_no_auth);
    // `parse_flags` exits the process on error (by design); the
    // inner parser is the testable surface for the Err arm.
    let err = parse_flags_inner(&["--insecure-no-auth=yes".to_owned()]).expect_err("bool value");
    assert!(err.to_string().contains("--insecure-no-auth"), "{err}");
}

#[test]
fn peel_local_flags_drops_locals_and_values() {
    let args: Vec<String> = [
        "share",
        "t",
        "b",
        "--topic",
        "infra",
        "--tags=a,b",
        "--data-dir",
        "d",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    let peeled = peel_local_flags(&args, &["topic", "tags"], &[]);
    assert_eq!(peeled, vec!["share", "t", "b", "--data-dir", "d"]);
    // The peeled remainder parses cleanly under the strict parser.
    let flags = parse_flags(&peeled).expect("peeled parses");
    assert_eq!(flags.common.positional, vec!["share", "t", "b"]);
}

#[test]
fn every_usage_head_resolves_to_a_usage_line() {
    for raw in USAGE.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("Env:") || line.starts_with("usage:") {
            continue;
        }
        let head = line.split_whitespace().next().unwrap_or("");
        for alt in head.split('|') {
            assert!(
                usage_for_command(alt).is_some(),
                "USAGE head {alt:?} (line: {line}) has no resolvable usage line"
            );
        }
    }
    // The W2-added commands resolve to their own lines.
    assert!(
        usage_for_command("learning")
            .expect("learning")
            .contains("learning report")
    );
    assert!(
        usage_for_command("trust")
            .expect("trust")
            .contains("trust [PATH]")
    );
    assert!(
        usage_for_command("untrust")
            .expect("untrust")
            .contains("untrust [PATH]")
    );
    assert!(
        usage_for_command("eval")
            .expect("eval")
            .contains("eval|bench")
    );
}

/// String literals in `main.rs` dispatch match arms: lines whose
/// trimmed form starts with a quote and carries a `=>`, taking
/// every quoted token before the arrow (`"repl" | "chat" =>`).
fn dispatcher_literals() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for line in include_str!("../main.rs").lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('"') {
            continue;
        }
        let Some(pattern) = trimmed.split("=>").next() else {
            continue;
        };
        let mut rest = pattern;
        while let Some(start) = rest.find('"') {
            // SAFETY-UTF8: `start + 1` crosses the ASCII `"` found by `find`.
            #[allow(clippy::string_slice)]
            let after = &rest[start + 1..];
            let Some(end) = after.find('"') else { break };
            // SAFETY-UTF8: `end` is the byte index of `"` in `after`.
            #[allow(clippy::string_slice)]
            let quoted = &after[..end];
            out.insert(quoted.to_owned());
            // SAFETY-UTF8: `end + 1` crosses that ASCII `"`.
            rest = {
                #[allow(clippy::string_slice)]
                {
                    &after[end + 1..]
                }
            };
        }
    }
    out
}

/// T43: the lib's `COMMAND_PATHS` table (which the binary-level
/// help test enumerates) cannot drift from the dispatcher: every
/// arm literal in `main.rs` is a table top, every table top is
/// dispatched, every non-meta top has a usage line, and every
/// USAGE head is dispatched.
#[test]
fn command_paths_table_matches_the_dispatcher() {
    use primecortex_cli::command_paths::COMMAND_PATHS;
    let dispatched = dispatcher_literals();
    let tops: BTreeSet<&str> = COMMAND_PATHS
        .iter()
        .filter_map(|path| path.first().copied())
        .collect();
    let missing: Vec<&String> = dispatched
        .iter()
        .filter(|d| !tops.contains(d.as_str()))
        .collect();
    assert!(
        missing.is_empty(),
        "dispatcher literals with no COMMAND_PATHS entry: {missing:?}"
    );
    let phantom: Vec<&&str> = tops.iter().filter(|t| !dispatched.contains(**t)).collect();
    assert!(
        phantom.is_empty(),
        "COMMAND_PATHS tops with no dispatcher arm: {phantom:?}"
    );
    for top in &tops {
        if matches!(*top, "help" | "--help" | "-h") {
            continue;
        }
        assert!(
            usage_for_command(top).is_some(),
            "no usage line for dispatcher command {top:?}"
        );
    }
    for raw in USAGE.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("Env:") || line.starts_with("usage:") {
            continue;
        }
        let head = line.split_whitespace().next().unwrap_or("");
        for alt in head.split('|') {
            assert!(
                dispatched.contains(alt),
                "USAGE head {alt:?} is not a dispatcher literal"
            );
        }
    }
}
