//! Discovered-procedure mining (T32): a turn that finished cleanly
//! still teaches when the successful path was *discovered* inside
//! it — a call failed and a changed retry worked, a verification
//! failed then passed, or a long exploration compressed into a
//! short final path. One lesson per pattern, distilled to
//! "When <trigger>, <action>" form (live reflector draft when a
//! real provider is configured, deterministic template otherwise)
//! and hard-guarded: no task answer values, no secrets, no
//! absolute temp paths, no ports may survive into the stored text
//! ([`guard_discovered_text`]).
//!
//! Scope is the turn-start *structure fingerprint*
//! ([`TurnStructure`], computed in `turn_setup` before the turn
//! can pollute the workspace listing), never the absolute cwd or
//! origin. Provenance is `sub_trajectory`: the fail→success
//! segment inside the turn is the evidence, exactly like the
//! pc27 miner — `verified_outcome` stays `false` and the
//! whole-episode gates are untouched. A turn that does not finish
//! cleanly mines nothing here.

#[cfg(test)]
pub(crate) use super::discovered_detect::detect_discovered;
pub(crate) use super::discovered_detect::{DiscoveredFacts, DiscoveredKind};

/// Structure identity of the turn, captured at turn start: the
/// workspace fingerprint scope (`fpws:…`, empty when the cwd
/// cannot be listed) and the path-only web probe (`fpweb:…`,
/// empty when the prompt carries no URL). Computed before any
/// tool runs so files the turn itself creates cannot change the
/// identity the lesson is scoped to.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnStructure {
    /// Workspace fingerprint scope (`fpws:<hash16>`) or empty.
    pub workspace_scope: String,
    /// Path-only web probe (`fpweb:<hash16>`) or empty.
    pub web_path_probe: String,
}

impl TurnStructure {
    /// Compute the structure identity for a turn about to start.
    #[must_use]
    pub fn at_turn_start(cwd: &str, user_text: &str) -> Self {
        let workspace_scope =
            primecortex_memory::workspace_scope(std::path::Path::new(cwd)).unwrap_or_default();
        let web_path_probe = first_http_url(user_text)
            .map(|url| primecortex_memory::web_path_probe(&url))
            .unwrap_or_default();
        Self {
            workspace_scope,
            web_path_probe,
        }
    }
}

/// First `http://`/`https://` URL token in `text`, if any.
fn first_http_url(text: &str) -> Option<String> {
    for token in text.split_whitespace() {
        let token = token.trim_matches(|c: char| {
            matches!(c, '"' | '\'' | '`' | '(' | ')' | '<' | '>' | ',' | ';')
        });
        let lower = token.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            return Some(token.to_owned());
        }
    }
    None
}

#[cfg(test)]
pub(crate) use super::discovered_write::template_lesson;
pub(crate) use super::discovered_write::write_discovered_lessons;
#[cfg(test)]
#[path = "discovered_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "discovered_tests2.rs"]
mod tests2;
