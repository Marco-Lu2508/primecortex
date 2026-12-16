//! Subject scopes for workspace lessons (T32 review item 2):
//! a lesson keyed by the program/script it is about, served
//! when that subject exists in the new workspace. See
//! [`subject_scope`] for the encoding.

use std::path::Path;

use crate::fingerprint::{fingerprint_scope_matches, is_fingerprint_scope};

/// Subject scope for a workspace lesson (T32 review item 2): the
/// lesson is about a *subject* — the relative path of the program
/// or script the triggering calls ran (`tool`, `ci/test.sh`) —
/// optionally precision-tagged with the writing turn's workspace
/// fingerprint. Encoding: `subj:<rel>` or
/// `subj:<rel>|fpws:<hash16>`. A subject lesson is served when
/// the subject exists (executable) in the new workspace, even if
/// the rest of the structure differs; the embedded fingerprint
/// is a precision signal (exact-structure matches rank first).
#[must_use]
pub fn subject_scope(subject: &str, workspace_fp: Option<&str>) -> String {
    let rel = subject.trim().trim_start_matches("./");
    match workspace_fp
        .map(str::trim)
        .filter(|f| f.starts_with("fpws:"))
    {
        Some(fp) => format!("subj:{rel}|{fp}"),
        None => format!("subj:{rel}"),
    }
}

/// Turn-start probe for one existing subject (`subj:<rel>`).
#[must_use]
pub fn subject_probe(subject: &str) -> String {
    format!("subj:{}", subject.trim().trim_start_matches("./"))
}

/// Whether `s` is a subject scope/probe (`subj:…`).
#[must_use]
pub fn is_subject_scope(s: &str) -> bool {
    s.trim().starts_with("subj:")
}

/// Whether `s` is any structure scope/probe (fingerprint or subject).
#[must_use]
pub fn is_structure_scope(s: &str) -> bool {
    is_fingerprint_scope(s) || is_subject_scope(s)
}

/// Parse a subject scope into (relative subject, embedded fpws
/// scope if present).
#[must_use]
pub fn parse_subject_scope(s: &str) -> Option<(String, Option<String>)> {
    let rest = s.trim().strip_prefix("subj:")?;
    let (rel, fp) = match rest.split_once('|') {
        Some((rel, fp)) => (rel, Some(fp.trim().to_owned())),
        None => (rest, None),
    };
    let rel = rel.trim();
    if rel.is_empty() {
        return None;
    }
    Some((rel.to_owned(), fp.filter(|f| f.starts_with("fpws:"))))
}

/// Executable subject candidates in `dir`: executable regular
/// files at the top level and one directory deep, as relative
/// paths (`tool`, `ci/test.sh`), sorted. Depth-bounded by design
/// (subjects are entry-point scripts, not whole-tree scans).
#[must_use]
pub fn workspace_subjects(dir: &Path) -> Vec<String> {
    fn is_exec_file(path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        if !meta.is_file() {
            return false;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            meta.permissions().mode() & 0o111 != 0
        }
        #[cfg(not(unix))]
        true
    }
    let mut out: Vec<String> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if is_exec_file(&path) {
            out.push(name);
        } else if path.is_dir()
            && let Ok(inner) = std::fs::read_dir(&path)
        {
            for sub in inner.flatten() {
                if is_exec_file(&sub.path()) {
                    out.push(format!("{}/{}", name, sub.file_name().to_string_lossy()));
                }
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Subject match predicate: a `subj:<rel>` probe matches a subject
/// scope with the same relative subject (embedded fingerprint
/// ignored — subject presence is the serving rule); an
/// `fpws:<hash>` probe matches a subject scope carrying exactly
/// that embedded fingerprint (precision signal). Anything else
/// (different subject, fp probe without the embedded tag) does
/// not match.
#[must_use]
pub fn subject_scope_matches(scope: &str, probe: &str) -> bool {
    let Some((rel, fp)) = parse_subject_scope(scope) else {
        return false;
    };
    if is_subject_scope(probe) {
        return parse_subject_scope(probe).is_some_and(|(prel, _)| prel == rel);
    }
    if is_fingerprint_scope(probe) {
        return fp.as_deref() == Some(probe.trim());
    }
    false
}

/// Structure-scope match dispatch (fingerprint or subject on
/// either side): subject rules when either side is a subject
/// scope, fingerprint rules otherwise.
#[must_use]
pub fn structure_scope_matches(scope: &str, probe: &str) -> bool {
    if is_subject_scope(scope) || is_subject_scope(probe) {
        subject_scope_matches(scope, probe)
    } else {
        fingerprint_scope_matches(scope, probe)
    }
}

/// Entry-point file names (no extension) that count as subjects
/// when named bare: a lesson about the `Makefile` is about that
/// file in a workspace that has one.
const ENTRY_FILE_NAMES: &[&str] = &[
    "Makefile",
    "makefile",
    "Dockerfile",
    "dockerfile",
    "Justfile",
    "justfile",
    "Taskfile",
    "Rakefile",
    "Gemfile",
];

/// Whether a relative path names an output-stem file
/// (`answer.txt` & friends): never a subject — the agent writes
/// it, so scoping a lesson to it would serve the lesson only
/// where a stale answer file happens to exist.
fn is_output_rel(rel: &str) -> bool {
    let base = rel.rsplit('/').next().unwrap_or(rel);
    let stem = base.split('.').next().unwrap_or(base).to_ascii_lowercase();
    matches!(stem.as_str(), "answer" | "output" | "result")
}

fn text_token_cores(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|tok| {
            tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '`' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | ',' | ';' | ':'
                )
            })
            .trim_end_matches('.')
            .to_owned()
        })
        .filter(|tok| !tok.is_empty())
        .collect()
}

/// The workspace subject an agent-reported lesson names (T37
/// item 1), if any: the model writes free text via `memory.add`
/// ("use `./tool --format=json` …", "When workspace tool fails
/// …"), so derivation scans the text, in mention order, for
/// an explicit slash path naming an existing file in `dir`
/// (`./tool`, `ci/test.sh`, `tools/helper.py`) first, then a
/// bare token equal to an executable subject in `dir`
/// (`tool`), an entry-point file name (`Makefile`), or an
/// existing top-level file name with an extension. Output-stem
/// files (`answer.txt`) never qualify. Token cores carrying
/// `=`/quotes/braces or URLs are skipped (assignments and
/// templates are not paths). `None` when nothing named exists
/// in `dir`.
#[must_use]
pub fn subject_named_in_text(text: &str, dir: &Path) -> Option<String> {
    let cores = text_token_cores(text);
    let usable = |core: &str| {
        !core.contains("://")
            && !core.contains('=')
            && !core.contains('"')
            && !core.contains('\'')
            && !core.contains('{')
            && !core.contains('<')
    };
    // Pass 1: explicit slash paths, in mention order.
    for core in &cores {
        if !core.contains('/') || core.starts_with('/') || !usable(core) {
            continue;
        }
        let mut rel = core.as_str();
        while let Some(rest) = rel.strip_prefix("./") {
            rel = rest;
        }
        if rel.is_empty()
            || rel
                .split('/')
                .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
            || is_output_rel(rel)
        {
            continue;
        }
        if dir.join(rel).is_file() {
            return Some(rel.to_owned());
        }
    }
    // Pass 2: bare names, in mention order.
    let subjects = workspace_subjects(dir);
    for core in &cores {
        if core.contains('/') || !usable(core) || is_output_rel(core) {
            continue;
        }
        if subjects.iter().any(|s| s == core) {
            return Some(core.clone());
        }
        let file_like = ENTRY_FILE_NAMES.contains(&core.as_str())
            || (core.contains('.')
                && core.rsplit('.').next().is_some_and(|ext| {
                    !ext.is_empty() && ext.chars().all(|c| c.is_ascii_alphanumeric())
                }));
        if file_like && dir.join(core).is_file() {
            return Some(core.clone());
        }
    }
    None
}

/// Probe subjects for turn-start serving (T37): the executable
/// subjects of [`workspace_subjects`] first (existing order),
/// then every other top-level regular file, sorted — so a
/// subject lesson about a non-executable entry file
/// (`Makefile`) also serves in a later workspace that has the
/// file. The caller caps the probe count.
#[must_use]
pub fn workspace_probe_subjects(dir: &Path) -> Vec<String> {
    let mut out = workspace_subjects(dir);
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    let mut files: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        if entry.path().is_file() {
            files.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    files.sort();
    for name in files {
        if !out.contains(&name) {
            out.push(name);
        }
    }
    out
}
