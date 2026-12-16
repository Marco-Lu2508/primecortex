//! Pattern-(a) specificity (T35 item 2): a failed→succeeded retry
//! only teaches a reusable procedure when the *interface*
//! changed — a flag (with any enumerated alphabetic value), a
//! subcommand, or a non-plumbing argument key. Changes that are
//! only internal bookkeeping (`session`, `timeout_ms`, ids,
//! retry/attempt counters) or a path merely made absolute are
//! plumbing and yield no lesson.

use super::discovered_shape::{changed_keys, command_flags, program_token, subcommand_word};

/// Path-valued argument keys whose "change" may be nothing but
/// relativize/absolutize normalization of the same path.
const PATH_KEYS: &[&str] = &[
    "path",
    "file_path",
    "filepath",
    "filePath",
    "target_path",
    "target",
    "dir",
    "directory",
    "file",
    "output",
    "input",
];

fn normalized_path_value(value: &serde_json::Value, cwd: &str) -> Option<String> {
    let raw = value.as_str()?;
    let mut p = raw.replace('\\', "/");
    if !cwd.is_empty() {
        let base = cwd.replace('\\', "/");
        if let Some(rest) = p.strip_prefix(&format!("{base}/")) {
            p = rest.to_owned();
        }
    }
    while let Some(rest) = p.strip_prefix("./") {
        p = rest.to_owned();
    }
    Some(p.trim_start_matches('/').to_owned())
}

/// Changed argument keys between a failed and a succeeded call,
/// minus plumbing keys and path-only normalizations (T35 item
/// 2). Empty = the retry changed nothing reusable.
pub(super) fn interface_keys(
    fail_args: &serde_json::Value,
    ok_args: &serde_json::Value,
    cwd: &str,
) -> Vec<String> {
    let fail_map = fail_args.as_object();
    changed_keys(fail_args, ok_args)
        .into_iter()
        .filter(|key| {
            if primecortex_memory::lessons_quality::is_plumbing_key(key) {
                return false;
            }
            if PATH_KEYS.contains(&key.as_str())
                && let (Some(old), Some(new)) = (
                    fail_map
                        .and_then(|m| m.get(key.as_str()))
                        .map(|v| normalized_path_value(v, cwd)),
                    ok_args
                        .get(key.as_str())
                        .map(|v| normalized_path_value(v, cwd)),
                )
                && old.is_some()
                && old == new
            {
                return false;
            }
            true
        })
        .collect()
}

/// Whether a long flag token is plumbing (`--timeout`,
/// `--session`, `--retry=3` normalized to `--retry`, …).
fn flag_is_plumbing(flag: &str) -> bool {
    let name = flag.split('=').next().unwrap_or(flag);
    primecortex_memory::lessons_quality::is_plumbing_key(name)
}

/// Sanitized changed shape for a shell retry that carries a real
/// interface change (T35 item 2): the succeeding program, its
/// subcommand when it changed, and the non-plumbing flags it
/// added/changed. `None` when the change is only a program
/// re-run, a value/code edit, or plumbing flags.
pub(super) fn shell_interface_shape(fail_command: &str, ok_command: &str) -> Option<String> {
    // A garbled program token (`./tool;`, a lone flag) is not a
    // procedure worth teaching (T37 item 2, generation side).
    let program = program_token(ok_command);
    if program.starts_with('-')
        || primecortex_memory::lesson_hygiene::command_item_problem(&program).is_some()
    {
        return None;
    }
    let fail_flags = command_flags(fail_command);
    let added: Vec<String> = command_flags(ok_command)
        .into_iter()
        .filter(|f| !fail_flags.contains(f) && !flag_is_plumbing(f))
        .collect();
    let new_sub = (subcommand_word(ok_command) != subcommand_word(fail_command))
        .then(|| subcommand_word(ok_command))
        .flatten();
    if added.is_empty() && new_sub.is_none() {
        return None;
    }
    let mut parts: Vec<String> = vec![program_token(ok_command)];
    if let Some(sub) = &new_sub {
        parts.push(sub.clone());
    }
    for flag in &added {
        if parts.len() >= 6 {
            break;
        }
        if !parts.contains(flag) {
            parts.push(flag.clone());
        }
    }
    parts.retain(|p| !p.is_empty());
    Some(parts.join(" "))
}
