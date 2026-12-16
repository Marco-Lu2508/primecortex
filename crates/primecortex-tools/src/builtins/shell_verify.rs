//! Fast verify loop for `shell.run` (masterplan 1.6): the `verify:`
//! marker, the filtered `cargo test` rewrite and the shared cargo
//! target opt-in. Moved out of `shell.rs` unchanged (B17 structure
//! split, behaviour-preserving); `shell.rs` re-exports these names
//! so its tests keep their original paths.

use std::collections::HashMap;

// ---------------------------------------------------------------------------
// Fast verify loop (masterplan 1.6): opt-in, explicit, never silent.
// ---------------------------------------------------------------------------

/// Harness env switch for filtered verify runs (primary documented
/// value: `1`). Read from the harness process environment here in
/// `shell.run`; it is scrubbed from children like every
/// `PRIMECORTEX_*` variable.
pub(crate) const VERIFY_FILTER_ENV: &str = "PRIMECORTEX_VERIFY_FILTER";
/// Harness env switch for the shared cargo target (value = target
/// directory path). Read here in `shell.run` and applied to the
/// child as `CARGO_TARGET_DIR` only when set and non-empty.
pub(crate) const SHARED_CARGO_TARGET_ENV: &str = "PRIMECORTEX_SHARED_CARGO_TARGET";
/// Per-command opt-in marker: a command starting with this prefix is
/// a verify command. The marker itself is consumed before execution;
/// filtering additionally requires [`VERIFY_FILTER_ENV`].
const VERIFY_MARKER: &str = "verify:";

/// Whether a `PRIMECORTEX_VERIFY_FILTER` value enables filtering.
/// Accepts `1` (documented), `true`, `yes`, `on` (trimmed,
/// case-insensitive); everything else — including unset, empty and
/// `0` — means off, i.e. commands run unchanged.
pub(crate) fn verify_filter_enabled(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Strip the leading `verify:` marker (after leading whitespace),
/// returning the remainder trimmed of leading whitespace. `None` when
/// the command carries no marker.
pub(crate) fn strip_verify_marker(command: &str) -> Option<&str> {
    command
        .trim_start()
        .strip_prefix(VERIFY_MARKER)
        .map(str::trim_start)
}

/// Whether the (marker-stripped) command uses shell syntax that
/// whitespace tokenisation cannot faithfully reproduce. Such commands
/// are never rewritten — a filtered rewrite must not silently change
/// what the shell would have executed.
fn has_shell_metachars(command: &str) -> bool {
    command.chars().any(|c| {
        matches!(
            c,
            '|' | '&' | ';' | '<' | '>' | '$' | '`' | '"' | '\'' | '\\' | '\n' | '\r' | '(' | ')'
        )
    })
}

/// Whether a token names the cargo binary (`cargo` or a path to it).
fn is_cargo_token(token: &str) -> bool {
    token == "cargo" || token.ends_with("/cargo") || token.ends_with("\\cargo")
}

/// Rewrite a simple `cargo test …` invocation to its filtered form,
/// or return `None` when the command is not a simple cargo-test call
/// (different command, shell metacharacters, malformed `-p`).
///
/// Filtered form: `cargo test --lib -p <first package> <rest…>`, or
/// with nextest: `cargo nextest run --lib -p <first package> <rest…>`.
/// `rest` preserves every other argument verbatim (including a
/// trailing `-- …` test-binary section); an existing `--lib` is
/// deduplicated; only the first `-p`/`--package` mention is kept.
pub(crate) fn filtered_cargo_test_command(inner: &str, nextest_available: bool) -> Option<String> {
    if has_shell_metachars(inner) {
        return None;
    }
    let tokens: Vec<&str> = inner.split_whitespace().collect();
    if tokens.len() < 2 || !is_cargo_token(tokens[0]) || tokens[1] != "test" {
        return None;
    }
    let mut package: Option<String> = None;
    let mut rest: Vec<String> = Vec::new();
    let mut i = 2usize;
    while i < tokens.len() {
        let tok = tokens[i];
        if tok == "--" {
            rest.push(tok.to_owned());
            rest.extend(tokens[i + 1..].iter().map(|s| (*s).to_owned()));
            break;
        } else if tok == "-p" || tok == "--package" {
            // Dangling flag: cargo would error; do not guess a rewrite.
            let value = tokens.get(i + 1)?;
            if package.is_none() {
                package = Some((*value).to_owned());
            }
            i += 2;
        } else if let Some(value) = tok.strip_prefix("--package=") {
            if value.is_empty() {
                return None;
            }
            if package.is_none() {
                package = Some(value.to_owned());
            }
            i += 1;
        } else if let Some(value) = tok.strip_prefix("-p=") {
            if value.is_empty() {
                return None;
            }
            if package.is_none() {
                package = Some(value.to_owned());
            }
            i += 1;
        } else if tok.len() > 2 && tok.starts_with("-p") {
            if package.is_none() {
                package = Some({
                    // FIXED (T50): was `&tok[2..]` — `-pä` sliced inside
                    // the 2-byte `ä`. `strip_prefix` is boundary-safe.
                    let value = tok.strip_prefix("-p").unwrap_or("");
                    value.to_owned()
                });
            }
            i += 1;
        } else if tok == "--lib" {
            // Deduplicated: `--lib` is added exactly once below.
            i += 1;
        } else {
            rest.push(tok.to_owned());
            i += 1;
        }
    }
    let mut parts: Vec<String> = if nextest_available {
        vec![
            "cargo".to_owned(),
            "nextest".to_owned(),
            "run".to_owned(),
            "--lib".to_owned(),
        ]
    } else {
        vec!["cargo".to_owned(), "test".to_owned(), "--lib".to_owned()]
    };
    if let Some(pkg) = package {
        parts.push("-p".to_owned());
        parts.push(pkg);
    }
    parts.extend(rest);
    Some(parts.join(" "))
}

/// What `shell.run` will actually execute for one caller command.
pub(crate) struct VerifyPlan {
    /// Command handed to the shell.
    pub(crate) effective: String,
    /// Caller used the `verify:` marker.
    pub(crate) marked: bool,
    /// Effective command is a filtered rewrite of a cargo-test call.
    pub(crate) filtered: bool,
}

/// Plan one `shell.run` execution. Filtering requires BOTH gates:
/// the `verify:` marker on the command AND
/// `PRIMECORTEX_VERIFY_FILTER` enabled. Without the marker the
/// command is byte-identical, whatever the env says; with the marker
/// but without the env (or for non-cargo-test / metacharacter
/// commands) only the marker is consumed and the remainder runs
/// unfiltered.
pub(crate) fn plan_verify_command(
    raw: &str,
    filter_enabled: bool,
    nextest_available: bool,
) -> VerifyPlan {
    match strip_verify_marker(raw) {
        Some(inner) => {
            if filter_enabled
                && let Some(rewritten) = filtered_cargo_test_command(inner, nextest_available)
            {
                return VerifyPlan {
                    effective: rewritten,
                    marked: true,
                    filtered: true,
                };
            }
            VerifyPlan {
                effective: inner.to_owned(),
                marked: true,
                filtered: false,
            }
        }
        None => VerifyPlan {
            effective: raw.to_owned(),
            marked: false,
            filtered: false,
        },
    }
}

/// Report a verify plan in the tool output. Unmarked commands keep
/// the historical output shape exactly; marked commands additionally
/// name the original command and whether filtering happened, so a
/// rewrite is visible in the result, never silent.
pub(crate) fn with_verify_fields(
    mut content: serde_json::Value,
    original_command: &str,
    plan: &VerifyPlan,
) -> serde_json::Value {
    if plan.marked
        && let Some(obj) = content.as_object_mut()
    {
        obj.insert("verify_marked".to_owned(), serde_json::Value::Bool(true));
        obj.insert(
            "verify_filtered".to_owned(),
            serde_json::Value::Bool(plan.filtered),
        );
        obj.insert(
            "original_command".to_owned(),
            serde_json::Value::String(original_command.to_owned()),
        );
    }
    content
}

/// Apply the shared-target opt-in to a child environment: only a set,
/// non-empty `PRIMECORTEX_SHARED_CARGO_TARGET` value sets
/// `CARGO_TARGET_DIR` on the child (replacing any inherited value for
/// that child — that replacement is exactly what setting the opt-in
/// asks for, and it is documented in the tool description). Without
/// it the environment passes through unchanged.
pub(crate) fn with_shared_cargo_target(
    mut env: HashMap<String, String>,
    shared: Option<&str>,
) -> HashMap<String, String> {
    if let Some(value) = shared.map(str::trim).filter(|v| !v.is_empty()) {
        env.insert("CARGO_TARGET_DIR".to_owned(), value.to_owned());
    }
    env
}

/// Whether `path_var` (a `PATH`-style list) contains an entry for
/// which `exists` finds `name`. The predicate is injected so the
/// search itself is testable without touching the filesystem.
pub(crate) fn path_contains_executable(
    path_var: Option<&std::ffi::OsStr>,
    name: &str,
    mut exists: impl FnMut(&std::path::Path) -> bool,
) -> bool {
    let Some(path_var) = path_var else {
        return false;
    };
    std::env::split_paths(path_var)
        .filter(|dir| !dir.as_os_str().is_empty())
        .any(|dir| exists(&dir.join(name)))
}

/// Whether a `cargo-nextest` executable is available on the harness
/// `PATH` (presence probe only; the binary is never invoked here).
pub(crate) fn nextest_available() -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        path_contains_executable(Some(&path), "cargo-nextest", is_executable_file)
    })
}

#[cfg(unix)]
fn is_executable_file(path: &std::path::Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable_file(path: &std::path::Path) -> bool {
    path.is_file()
}
