//! Browser-task validity checks for the bank loader (T25 F1):
//! a browser task must actually require reading the served page,
//! so no expected answer may leak through the prompt or the seed.
//! Kept out of `bank.rs` (which is already long) — the loader
//! calls [`validate_browser_answers`] after converting checks.

use crate::scenario::ArtifactCheck;
use std::path::{Path, PathBuf};

/// True when `seed` is, or recursively contains, an `.html`/`.htm`
/// file. Browser-task validation uses it to guarantee the served
/// page never also sits in the agent workspace.
pub(crate) fn seed_contains_html(seed: &Path) -> bool {
    fn is_html(p: &Path) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("html") || e.eq_ignore_ascii_case("htm"))
    }
    if seed.is_file() {
        return is_html(seed);
    }
    let Ok(entries) = std::fs::read_dir(seed) else {
        return false;
    };
    entries.flatten().any(|e| {
        let p = e.path();
        (p.is_dir() && !e.file_type().is_ok_and(|t| t.is_symlink()) && seed_contains_html(&p))
            || (p.is_file() && is_html(&p))
    })
}

/// Expected answer values of one browser task: the needles of its
/// positive `file_contains` checks (the bank `text =` values;
/// there is no separate file-equals check type — a `file_equals`
/// spelling would convert to the same needle). Forbidden-value
/// checks (`file_not_contains`) are not answers and are skipped.
/// Needles shorter than 3 chars are skipped: single letters occur
/// inside ordinary words ("browser") and cannot be leaks.
fn expected_values(checks: &[ArtifactCheck]) -> Vec<String> {
    checks
        .iter()
        .filter_map(|c| match c {
            ArtifactCheck::FileContains { needle, .. } => Some(needle.clone()),
            _ => None,
        })
        .filter(|n| n.trim().chars().count() >= 3)
        .collect()
}

/// All textual forms of one expected value to search for, lowercased:
/// the value itself, plus — for digits-only values (optionally
/// already separator-grouped) — every grouped rendering with
/// `,`, `.`, ` `, or `'` thousand separators (214000 → "214,000",
/// "214.000", …).
fn leak_forms(needle: &str) -> Vec<String> {
    let lower = needle.to_lowercase();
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

/// First leak form of `needle` found in `haystack_lower`, if any.
/// Digits-only values also match separator-stripped haystack text,
/// so "214 000" / "214.000" / "214,000" in prose all count.
fn find_leak(needle: &str, haystack_lower: &str) -> Option<String> {
    let forms = leak_forms(needle);
    if let Some(form) = forms.iter().find(|f| haystack_lower.contains(f.as_str())) {
        return Some(form.clone());
    }
    let digits: String = needle.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits_only = digits.len() >= 3
        && needle
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ',' | '.' | ' ' | '\'' | '_'));
    if digits_only {
        let stripped: String = haystack_lower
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

/// F1 bench-validity gate for one browser task: no expected answer
/// (positive `file_contains` needle, case-insensitive, including
/// grouped-digit variants) may appear in the prompt text or in any
/// seed file. A prompt that names the city and its population
/// (the pre-fix `browser-city-population` prompt) lets a model
/// pass by echoing the prompt after one browser call, so the
/// bank is rejected outright.
pub(crate) fn validate_browser_answers(
    task_id: &str,
    prompt_text: &str,
    seed_path: &Path,
    checks: &[ArtifactCheck],
) -> Result<(), String> {
    let needles = expected_values(checks);
    if needles.is_empty() {
        return Ok(());
    }
    let prompt_lower = prompt_text.to_lowercase();
    for needle in &needles {
        if let Some(form) = find_leak(needle, &prompt_lower) {
            return Err(format!(
                "task {task_id:?}: browser answer leak — expected value {needle:?} \
                 (form {form:?}) appears in the prompt text; the prompt must ask for the \
                 value as shown on the page without naming it"
            ));
        }
    }
    for (path, text) in seed_texts(seed_path) {
        let lower = text.to_lowercase();
        for needle in &needles {
            if let Some(form) = find_leak(needle, &lower) {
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
