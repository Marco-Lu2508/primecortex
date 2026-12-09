//! `fs.grep` pattern matching: literal substring or regex, with
//! optional case-insensitivity. Kept separate so `fs.rs` stays
//! focused on the tool definitions themselves.

use primecortex_types::{PrimeCortexError, Result};

pub(crate) enum Matcher {
    Literal {
        needle: String,
        case_insensitive: bool,
    },
    Regex {
        regex: regex::Regex,
    },
}

pub(crate) fn build_matcher(
    pattern: &str,
    literal: bool,
    case_insensitive: bool,
) -> Result<Matcher> {
    if literal {
        return Ok(Matcher::Literal {
            needle: if case_insensitive {
                pattern.to_lowercase()
            } else {
                pattern.to_owned()
            },
            case_insensitive,
        });
    }
    let flags = if case_insensitive { "(?i)" } else { "" };
    let regex = regex::Regex::new(&format!("{flags}{pattern}")).map_err(|e| {
        PrimeCortexError::InvalidInput(format!("fs.grep invalid regex `{pattern}`: {e}"))
    })?;
    Ok(Matcher::Regex { regex })
}

pub(crate) fn matcher_matches(matcher: &Matcher, line: &str) -> bool {
    match matcher {
        Matcher::Literal {
            needle,
            case_insensitive,
        } => {
            if *case_insensitive {
                line.to_lowercase().contains(needle)
            } else {
                line.contains(needle.as_str())
            }
        }
        Matcher::Regex { regex } => regex.is_match(line),
    }
}

/// Heuristic binary check: a NUL byte in the first 8 KiB.
pub(crate) fn is_probably_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8192).any(|&b| b == 0)
}
