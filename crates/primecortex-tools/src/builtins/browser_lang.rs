//! Browser language resolution: one validated tag driving both the
//! Chromium `--lang=<tag>` flag and the CDP `acceptLanguage` override,
//! so the rendered browser follows the operator's language instead of
//! a hard-coded locale.
//!
//! Resolution order:
//! 1. `PRIMECORTEX_BROWSER_LANG` (explicit operator override),
//! 2. the configured UI language (`harness.json` in the data dir,
//!    resolved through the same env chain as browser profiles:
//!    `$PRIMECORTEX_DATA_DIR`, then `$XDG_DATA_HOME/primecortex`,
//!    then `<cwd>/primecortex-data`; only when that file exists, so
//!    the built-in default never shadows the locale below),
//! 3. `LC_ALL`, then `LANG` (POSIX forms like `de_DE.UTF-8` become
//!    `de-DE`; `C`/`POSIX` are treated as unset),
//! 4. `en-US`.
//!
//! Every candidate is validated as a plain BCP-47-style tag (ASCII
//! letters/digits/hyphen, <= 35 chars, no empty subtags); junk skips
//! to the next source and ultimately falls back to `en-US`. Because
//! only that character set survives, the tag is header-injection
//! safe in both the argv flag and the `Accept-Language` list.

use super::browser_session::resolve_browser_data_dir;
use super::harness_config::HarnessConfig;
use std::path::PathBuf;

/// Fallback tag when no source yields a valid language.
const FALLBACK_TAG: &str = "en-US";
/// Env var overriding the browser language.
const BROWSER_LANG_ENV: &str = "PRIMECORTEX_BROWSER_LANG";

/// A validated browser language tag plus its derived forms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BrowserLanguage {
    tag: String,
}

impl BrowserLanguage {
    /// The canonical tag (for example `de-DE`).
    #[must_use]
    pub(crate) fn tag(&self) -> &str {
        &self.tag
    }

    /// Chromium flag form: `--lang=<tag>`.
    #[must_use]
    pub(crate) fn lang_arg(&self) -> String {
        format!("--lang={}", self.tag())
    }

    /// `Accept-Language` list: `<tag>,<primary>;q=0.9,en-US;q=0.8,en;q=0.7`
    /// with duplicates removed (for `en-US` this is `en-US,en;q=0.9`).
    #[must_use]
    pub(crate) fn accept_language(&self) -> String {
        let primary = self.tag().split('-').next().unwrap_or(self.tag());
        let candidates: [(&str, Option<&str>); 4] = [
            (self.tag.as_str(), None),
            (primary, Some("0.9")),
            ("en-US", Some("0.8")),
            ("en", Some("0.7")),
        ];
        let mut seen: Vec<String> = Vec::new();
        let mut parts: Vec<String> = Vec::new();
        for (value, quality) in candidates {
            let key = value.to_ascii_lowercase();
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            parts.push(match quality {
                Some(q) => format!("{value};q={q}"),
                None => value.to_owned(),
            });
        }
        parts.join(",")
    }
}

/// Normalize and validate one raw candidate (`de_DE.UTF-8`, `DE-de`,
/// `zh_hans`, ...) into a canonical tag, or `None` when it is junk.
/// Canonical case: primary subtag lowercased, a two-letter second
/// subtag uppercased (region), a four-letter subtag titlecased
/// (script), everything else lowercased.
fn normalize_language_tag(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    // Strip POSIX locale suffixes: `de_DE.UTF-8`, `en_US@euro`.
    let head = trimmed.split(['.', '@']).next().unwrap_or("");
    if head.is_empty() || head.eq_ignore_ascii_case("C") || head.eq_ignore_ascii_case("POSIX") {
        return None;
    }
    let normalized = head.replace('_', "-");
    if normalized.len() > 35 || normalized.is_empty() {
        return None;
    }
    let mut subtags: Vec<String> = Vec::new();
    for (index, subtag) in normalized.split('-').enumerate() {
        if subtag.is_empty()
            || subtag.len() > 8
            || !subtag.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return None;
        }
        if index == 0 {
            if subtag.len() < 2 || !subtag.chars().all(|c| c.is_ascii_alphabetic()) {
                return None;
            }
            subtags.push(subtag.to_ascii_lowercase());
        } else if subtag.len() == 2 && subtag.chars().all(|c| c.is_ascii_alphabetic()) {
            subtags.push(subtag.to_ascii_uppercase());
        } else if subtag.len() == 4 && subtag.chars().all(|c| c.is_ascii_alphabetic()) {
            let lower = subtag.to_ascii_lowercase();
            let mut chars = lower.chars();
            let first = chars
                .next()
                .map(|c| c.to_ascii_uppercase())
                .unwrap_or_default();
            subtags.push(format!("{first}{}", chars.as_str()));
        } else {
            subtags.push(subtag.to_ascii_lowercase());
        }
    }
    if subtags.is_empty() {
        return None;
    }
    Some(subtags.join("-"))
}

/// Pure resolution over injected sources (unit-tested): the first
/// candidate that validates wins; all-junk/unset yields `en-US`.
#[must_use]
pub(crate) fn resolve_browser_language_from(
    browser_lang_env: Option<&str>,
    configured_ui_language: Option<&str>,
    lc_all: Option<&str>,
    lang: Option<&str>,
) -> BrowserLanguage {
    for candidate in [browser_lang_env, configured_ui_language, lc_all, lang] {
        if let Some(tag) = candidate.and_then(normalize_language_tag) {
            return BrowserLanguage { tag };
        }
    }
    BrowserLanguage {
        tag: FALLBACK_TAG.to_owned(),
    }
}

/// The configured UI language from `<data_dir>/harness.json`, but
/// only when that file exists (a missing file means "not configured"
/// and must not shadow `LC_ALL`/`LANG` with the `en` default).
fn configured_ui_language() -> Option<String> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let data_dir = resolve_browser_data_dir(
        std::env::var_os("PRIMECORTEX_DATA_DIR"),
        std::env::var_os("XDG_DATA_HOME"),
        &cwd,
    );
    // An explicit CLI `--data-dir` is not visible from inside the
    // tools crate; the env chain above is the same one browser
    // profiles resolve through, so both agree in practice.
    if HarnessConfig::path(&data_dir).is_file() {
        Some(HarnessConfig::load(&data_dir).language)
    } else {
        None
    }
}

/// Resolve the browser language from the live environment
/// (`PRIMECORTEX_BROWSER_LANG`, configured UI language, `LC_ALL`,
/// `LANG`, else `en-US`). Used by every launch/identity site so
/// `--lang` and `Accept-Language` can never disagree.
#[must_use]
pub(crate) fn browser_language() -> BrowserLanguage {
    resolve_browser_language_from(
        std::env::var(BROWSER_LANG_ENV).ok().as_deref(),
        configured_ui_language().as_deref(),
        std::env::var("LC_ALL").ok().as_deref(),
        std::env::var("LANG").ok().as_deref(),
    )
}

#[cfg(test)]
#[path = "browser_lang_tests.rs"]
mod tests;
