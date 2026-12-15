//! Bank answer-leak validation (T25 F1 for browser tasks, T30 for
//! every kind): a task must actually require doing the work, so no
//! expected answer may leak through the prompt — and, for browser
//! tasks, through the seed either. Kept out of `bank.rs` — the
//! loader calls [`validate_prompt_answers`] for every task and
//! [`validate_browser_answers`] additionally for browser tasks.

use crate::scenario::ArtifactCheck;
use std::path::{Path, PathBuf};

/// True when `seed` is, or recursively contains, an `.html`/`.htm`
/// file. Browser-task validation uses it to guarantee the served
/// page never also sits in the agent workspace.
///
/// Symlink policy (PROV-13): an `.html`-named symlink counts as a
/// leak; a directory symlink is followed only when its canonical
/// target stays inside the seed root, with a visited-set guard so
/// link loops terminate. (The seed COPY path separately refuses
/// symlinked entries outright — see `copy_seed`.)
pub(crate) fn seed_contains_html(seed: &Path) -> bool {
    fn is_html(p: &Path) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
    }
    fn walk(
        dir: &Path,
        seed_canon: &Path,
        visited: &mut std::collections::HashSet<PathBuf>,
    ) -> bool {
        let Ok(canon) = dir.canonicalize() else {
            return false;
        };
        if !visited.insert(canon) {
            return false;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let p = entry.path();
            if file_type.is_symlink() {
                if is_html(&p) {
                    return true;
                }
                if let Ok(target) = p.canonicalize()
                    && target.starts_with(seed_canon)
                    && target.is_dir()
                    && walk(&target, seed_canon, visited)
                {
                    return true;
                }
                continue;
            }
            if file_type.is_dir() && walk(&p, seed_canon, visited) {
                return true;
            }
            if file_type.is_file() && is_html(&p) {
                return true;
            }
        }
        false
    }
    let Ok(md) = std::fs::symlink_metadata(seed) else {
        return false;
    };
    if md.is_file() && !md.file_type().is_symlink() {
        return is_html(seed);
    }
    let seed_canon = seed.canonicalize().unwrap_or_else(|_| seed.to_path_buf());
    walk(seed, &seed_canon, &mut std::collections::HashSet::new())
}

/// Placeholder needle for the per-seed fixture confirmation code
/// (see `super::routes::confirmation_code`): the runner substitutes
/// the derived code per run, and the literal code is a function of
/// the run seed, never of the prompt, so the placeholder needle
/// itself is never a leak.
pub(crate) const SEED_CODE_PLACEHOLDER: &str = "__BENCH_CODE__";

/// Normalize text for leak comparison: lowercase and collapse every
/// whitespace run to one space (T30), so a needle split across
/// lines or padded with extra spaces still matches.
fn normalize(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Expected answer values of one task: the needles of its positive
/// `file_contains` checks, minus the per-check `allow_in_prompt`
/// exemptions (instructional literals such as a required output
/// phrase or a format word the prompt must name) and minus the
/// per-seed code placeholder. Forbidden-value checks
/// (`file_not_contains`) are not answers and are skipped. Needles
/// shorter than 3 chars are skipped: single letters occur inside
/// ordinary words ("browser") and cannot be leaks.
fn expected_values(checks: &[ArtifactCheck], allowed: &[String]) -> Vec<String> {
    checks
        .iter()
        .filter_map(|c| match c {
            ArtifactCheck::FileContains { needle, .. } => Some(needle.clone()),
            _ => None,
        })
        .filter(|n| {
            n.trim().chars().count() >= 3
                && n != SEED_CODE_PLACEHOLDER
                && !allowed.iter().any(|a| a == n)
        })
        .collect()
}

/// All textual forms of one expected value to search for,
/// normalized (lowercase, single spaces): the value itself, plus —
/// for digits-only values (optionally already separator-grouped) —
/// every grouped rendering with `,`, `.`, ` `, or `'` thousand
/// separators (214000 → "214,000", "214.000", …).
fn leak_forms(needle: &str) -> Vec<String> {
    let lower = normalize(needle);
    let mut forms = vec![lower];
    let digits: String = needle.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits_only = !digits.is_empty()
        && needle
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | ' ' | '\'' | '_'));
    if digits_only {
        for sep in [',', '.', ' ', '\''] {
            let grouped = group_thousands(&digits, sep);
            if !forms.contains(&grouped) {
                forms.push(grouped);
            }
        }
    }
    forms
}

/// Group a digit string in threes from the right with `sep`.
fn group_thousands(digits: &str, sep: char) -> String {
    let bytes: Vec<char> = digits.chars().collect();
    let mut out = String::new();
    for (i, ch) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i).is_multiple_of(3) {
            out.push(sep);
        }
        out.push(*ch);
    }
    out
}

/// First leak form of `needle` found in normalized `haystack`.
/// Digits-only values also match separator-stripped haystack text,
/// so "214 000" / "214.000" / "214,000" in prose all count.
fn find_leak(needle: &str, haystack: &str) -> Option<String> {
    let forms = leak_forms(needle);
    if let Some(form) = forms.iter().find(|f| haystack.contains(f.as_str())) {
        return Some(form.clone());
    }
    let digits: String = needle.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits_only = digits.len() >= 3
        && needle
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | ' ' | '\'' | '_'));
    if digits_only {
        let stripped: String = haystack
            .chars()
            .filter(|c| !matches!(c, ',' | '.' | '\'' | '_'))
            .collect();
        if stripped.contains(&digits) {
            return Some(digits);
        }
    }
    None
}

/// Read every seed file (recursive, symlinks not followed) as
/// lossy text, capped per file. Returns `(path, text)` pairs.
fn seed_texts(seed: &Path) -> Vec<(PathBuf, String)> {
    const MAX_BYTES: u64 = 1_000_000;
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, String)>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let is_link = entry.file_type().is_ok_and(|t| t.is_symlink());
            if is_link {
                continue;
            }
            if p.is_dir() {
                walk(&p, out);
            } else if p.is_file()
                && let Ok(bytes) = std::fs::read(&p)
            {
                let len = bytes
                    .len()
                    .min(usize::try_from(MAX_BYTES).unwrap_or(usize::MAX));
                out.push((p, String::from_utf8_lossy(&bytes[..len]).into_owned()));
            }
        }
    }
    if seed.is_file() && !seed.is_symlink() {
        return match std::fs::read(seed) {
            Ok(bytes) => {
                let len = bytes
                    .len()
                    .min(usize::try_from(MAX_BYTES).unwrap_or(usize::MAX));
                vec![(
                    seed.to_path_buf(),
                    String::from_utf8_lossy(&bytes[..len]).into_owned(),
                )]
            }
            Err(_) => Vec::new(),
        };
    }
    let mut out = Vec::new();
    if seed.is_dir() {
        walk(seed, &mut out);
    }
    out
}

/// Prompt-leak gate for every task kind (T30): no expected answer
/// (positive `file_contains` needle, normalized case/whitespace,
/// including grouped-digit variants and the per-seed confirmation
/// placeholder's derived siblings) may appear in the prompt text,
/// unless that check carries `allow_in_prompt = true` (the
/// `allowed` needles). A prompt that states its own answer ("there
/// are 2", "Ada and Grace") lets a model pass by echoing the
/// prompt, so the bank is rejected outright.
pub(crate) fn validate_prompt_answers(
    task_id: &str,
    prompt_text: &str,
    checks: &[ArtifactCheck],
    allowed: &[String],
) -> Result<(), String> {
    let needles = expected_values(checks, allowed);
    if needles.is_empty() {
        return Ok(());
    }
    let prompt_norm = normalize(prompt_text);
    for needle in &needles {
        if let Some(form) = find_leak(needle, &prompt_norm) {
            return Err(format!(
                "task {task_id:?}: answer leak — expected value {needle:?} \
                 (form {form:?}) appears in the prompt text; the prompt must ask for the \
                 value without naming it (or mark the check allow_in_prompt = true when \
                 the literal is an instruction, not an answer)"
            ));
        }
    }
    Ok(())
}

/// F1 bench-validity gate for one browser task: the prompt gate
/// above, plus no expected answer in any seed file (seed files are
/// copied into the workspace, so an answer there is readable
/// without the browser).
pub(crate) fn validate_browser_answers(
    task_id: &str,
    prompt_text: &str,
    seed_path: &Path,
    checks: &[ArtifactCheck],
    allowed: &[String],
) -> Result<(), String> {
    validate_prompt_answers(task_id, prompt_text, checks, allowed)?;
    let needles = expected_values(checks, allowed);
    if needles.is_empty() {
        return Ok(());
    }
    for (path, text) in seed_texts(seed_path) {
        let norm = normalize(&text);
        for needle in &needles {
            if let Some(form) = find_leak(needle, &norm) {
                return Err(format!(
                    "task {task_id:?}: browser answer leak — expected value {needle:?} \
                     (form {form:?}) appears in seed file {}; seed files are copied into \
                     the workspace and must not contain the answer",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}
