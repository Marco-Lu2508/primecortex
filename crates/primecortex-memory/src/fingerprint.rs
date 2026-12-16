//! Structure fingerprints for transferable lesson scopes (T32).
//!
//! A lesson scoped to an absolute cwd or an origin with a port can
//! never match the next instance of the same structure (fresh temp
//! workspace, different fixture port). A fingerprint scope instead
//! keys the lesson to the *structure* only:
//!
//! - **Workspace** (`fpws:<hash16>`): SHA-256 (first 16 hex chars)
//!   over a canonical material string built from the sorted
//!   top-level entry *names* in the directory (no paths, the cwd
//!   itself excluded) plus the sorted names of top-level executable
//!   regular files (Unix exec bits; empty set elsewhere). Two temp
//!   dirs seeded with the same top level hash identically; an
//!   extra or missing top-level entry changes the hash.
//! - **Web** (`fpweb:<path-hash16>:<title-hash16>`): the path hash
//!   covers the URL *path pattern* only (scheme, host and port are
//!   excluded; all-digit and long-hex path segments collapse to
//!   `{n}`), the title hash covers the sorted, deduplicated
//!   lowercase alphanumeric tokens (length ≥ 2) of the page title.
//!   At turn start the title is unknowable (no page fetched yet),
//!   so retrieval also accepts a path-only probe
//!   (`fpweb:<path-hash16>`) which matches on the path component;
//!   a full probe must match both components. A different path
//!   pattern or (on a full probe) a different title never matches.
//!
//! Matching lives in [`crate::lessons::scope_matches`] for exact
//! fingerprint probes and in
//! [`MemoryStore::lessons_for_fingerprint`](crate::lessons) style
//! retrieval on the store (see `lessons.rs`); this module only
//! computes fingerprints and the pure match predicate.

use sha2::{Digest, Sha256};
use std::path::Path;

/// First 16 hex chars of the SHA-256 of `material` (the ledger-hash
/// convention used across the learning layer).
#[must_use]
pub fn fingerprint_hash16(material: &str) -> String {
    Sha256::digest(material.as_bytes())
        .iter()
        .take(8)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Workspace fingerprint scope (`fpws:<hash16>`) for `dir`, or
/// `None` when the directory cannot be listed. Material: sorted
/// top-level names, then the sorted executable-file names.
#[must_use]
pub fn workspace_scope(dir: &Path) -> Option<String> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut names: Vec<String> = Vec::new();
    let mut exec_names: Vec<String> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        names.push(name.clone());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let is_exec_file = entry
                .metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0);
            if is_exec_file {
                exec_names.push(name);
            }
        }
        #[cfg(not(unix))]
        {
            let _ = &name;
        }
    }
    names.sort();
    exec_names.sort();
    let material = format!(
        "fpws-v1\n{}\n--exec--\n{}",
        names.join("\n"),
        exec_names.join("\n")
    );
    Some(format!("fpws:{}", fingerprint_hash16(&material)))
}

/// URL path pattern: scheme/host/port/query/fragment stripped,
/// all-digit segments and long hex-ish id segments collapsed to
/// `{n}`. A URL without a path yields `/`.
#[must_use]
pub fn url_path_pattern(url: &str) -> String {
    let trimmed = url.trim();
    let after_scheme = match trimmed.split_once("://") {
        Some((_, rest)) => rest,
        None => trimmed,
    };
    let path = match after_scheme.find('/') {
        Some(idx) => &after_scheme[idx..],
        None => "/",
    };
    let path = path
        .split(['?', '#'])
        .next()
        .unwrap_or("/")
        .trim_end_matches('/');
    let segments: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            if is_id_segment(seg) {
                "{n}".to_owned()
            } else {
                seg.to_owned()
            }
        })
        .collect();
    if segments.is_empty() {
        "/".to_owned()
    } else {
        format!("/{}", segments.join("/"))
    }
}

/// Whether a path segment looks like a per-instance id (all digits,
/// or ≥8 hex chars containing a digit) rather than structure.
fn is_id_segment(seg: &str) -> bool {
    if seg.is_empty() {
        return false;
    }
    if seg.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    seg.len() >= 8
        && seg.bytes().all(|b| b.is_ascii_hexdigit())
        && seg.bytes().any(|b| b.is_ascii_digit())
}

/// Sorted, deduplicated lowercase alphanumeric title tokens
/// (length ≥ 2).
#[must_use]
pub fn title_tokens(title: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in title
        .to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
    {
        if tok.len() >= 2 && !out.iter().any(|t| t == tok) {
            out.push(tok.to_owned());
        }
    }
    out.sort();
    out
}

/// Hash of the URL path pattern alone (the turn-start web probe
/// component).
#[must_use]
pub fn web_path_hash(url: &str) -> String {
    fingerprint_hash16(&format!("fpweb-path-v1\n{}", url_path_pattern(url)))
}

/// Hash of the sorted title tokens alone.
#[must_use]
pub fn web_title_hash(title: &str) -> String {
    fingerprint_hash16(&format!("fpweb-title-v1\n{}", title_tokens(title).join(" ")))
}

/// Full web fingerprint scope (`fpweb:<path>:<title>`) for a page.
#[must_use]
pub fn web_scope(url: &str, title: &str) -> String {
    format!(
        "fpweb:{}:{}",
        web_path_hash(url),
        web_title_hash(title)
    )
}

/// Path-only web probe (`fpweb:<path>`) computable before any page
/// is fetched (turn start).
#[must_use]
pub fn web_path_probe(url: &str) -> String {
    format!("fpweb:{}", web_path_hash(url))
}

/// Whether `s` is a fingerprint scope/probe (`fpws:…`/`fpweb:…`).
#[must_use]
pub fn is_fingerprint_scope(s: &str) -> bool {
    let s = s.trim();
    s.starts_with("fpws:") || s.starts_with("fpweb:")
}

struct FpParts {
    kind: &'static str,
    first: String,
    second: Option<String>,
}

fn parse_fp(s: &str) -> Option<FpParts> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix("fpws:") {
        let first = rest.trim();
        if first.is_empty() || first.contains(':') {
            return None;
        }
        return Some(FpParts {
            kind: "fpws",
            first: first.to_owned(),
            second: None,
        });
    }
    let rest = s.strip_prefix("fpweb:")?;
    let mut split = rest.split(':');
    let first = split.next()?.trim();
    let second = split.next().map(str::trim);
    if first.is_empty() || split.next().is_some() {
        return None;
    }
    match second {
        Some(second) if second.is_empty() => None,
        _ => Some(FpParts {
            kind: "fpweb",
            first: first.to_owned(),
            second: second.map(str::to_owned),
        }),
    }
}

/// Fingerprint match predicate: kinds and first components must be
/// equal; when both sides carry a second (title) component it must
/// match too. A path-only web probe therefore matches a full web
/// scope with the same path pattern, while any structure change
/// (different workspace hash, different path pattern, different
/// title on a full probe) does not match.
#[must_use]
pub fn fingerprint_scope_matches(scope: &str, probe: &str) -> bool {
    let (Some(a), Some(b)) = (parse_fp(scope), parse_fp(probe)) else {
        return false;
    };
    if a.kind != b.kind || a.first != b.first {
        return false;
    }
    match (&a.second, &b.second) {
        (Some(x), Some(y)) => x == y,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let facts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "pc-t32-fp-{tag}-{}-{facts}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        dir
    }

    #[test]
    fn same_structure_two_temp_dirs_hash_equal() {
        let a = temp_dir("a");
        let b = temp_dir("b");
        for name in ["seed", "prompt.txt", ".keep"] {
            std::fs::write(a.join(name), "").expect("write a");
            std::fs::write(b.join(name), "").expect("write b");
        }
        assert_eq!(workspace_scope(&a), workspace_scope(&b));
        // Different structure (one extra top-level entry) differs.
        std::fs::write(b.join("extra.txt"), "").expect("write extra");
        assert_ne!(workspace_scope(&a), workspace_scope(&b));
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
    }

    #[test]
    fn web_fingerprint_ignores_port_and_numeric_ids() {
        let one = web_scope("http://127.0.0.1:8912/items/42?x=1", "Order Board");
        let two = web_scope("http://localhost:7901/items/777", "order board!");
        assert_eq!(one, two, "port/host/id/title-punct must not matter");
        assert_ne!(
            web_scope("http://127.0.0.1:8912/items/42", "Order Board"),
            web_scope("http://127.0.0.1:8912/cart/42", "Order Board"),
            "different path pattern must differ"
        );
        assert_ne!(
            web_scope("http://h:1/items/42", "Order Board"),
            web_scope("http://h:1/items/42", "Cart Summary"),
            "different title tokens must differ"
        );
    }

    #[test]
    fn path_only_probe_matches_full_scope_on_path_component() {
        let full = web_scope("http://127.0.0.1:8912/a/b", "Some Title");
        let probe = web_path_probe("http://other-host:1234/a/b");
        assert!(fingerprint_scope_matches(&full, &probe));
        let other = web_path_probe("http://other-host:1234/a/c");
        assert!(!fingerprint_scope_matches(&full, &other));
        let wrong_title = web_scope("http://h/a/b", "Other Title");
        assert!(!fingerprint_scope_matches(&full, &wrong_title));
    }
}
