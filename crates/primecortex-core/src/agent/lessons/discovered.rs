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

    /// Turn-start structure probes in serving order: the exact
    /// workspace fingerprint first (precision tier), then a
    /// subject probe per subject present in `cwd` (executable
    /// subjects first, then top-level files; cap 32 — T37 item
    /// 1: a subject lesson about a non-executable entry file
    /// serves wherever that file exists). Web lessons are not
    /// probed here — they serve at observation time (see
    /// `lessons::web_inject`).
    #[must_use]
    pub fn probes(&self, cwd: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if !self.workspace_scope.is_empty() {
            out.push(self.workspace_scope.clone());
        }
        for subject in primecortex_memory::workspace_probe_subjects(std::path::Path::new(cwd))
            .into_iter()
            .take(32)
        {
            out.push(primecortex_memory::subject_probe(&subject));
        }
        out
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
#[path = "discovered_hygiene_tests.rs"]
mod hygiene_tests;
#[cfg(test)]
#[path = "learning_track_t51_tests.rs"]
mod learning_track_t51_tests;
#[cfg(test)]
#[path = "learning_track_t52_tests.rs"]
mod learning_track_t52_tests;
#[cfg(test)]
#[path = "discovered_quality_tests.rs"]
mod quality_tests;
#[cfg(test)]
#[path = "discovered_t44_tests.rs"]
mod t44_tests;
#[cfg(test)]
#[path = "discovered_t51_tests.rs"]
mod t51_tests;
#[cfg(test)]
#[path = "discovered_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "discovered_tests2.rs"]
mod tests2;
#[cfg(test)]
#[path = "discovered_web_tests.rs"]
mod web_tests;
