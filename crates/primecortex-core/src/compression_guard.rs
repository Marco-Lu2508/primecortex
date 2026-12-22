//! Pure helpers that keep tool calls and results paired during context
//! compression and detect blank model stops.

/// Canonical form of a tool call id, used only for comparison.
///
/// Trims, lowercases ASCII and collapses every run of `:`, `/` and `_` into a
/// single `_`. A `-` is kept, so `call-1` and `call_1` remain distinct.
pub fn canonical_tool_id(id: &str) -> String {
    let id = id.trim();
    let mut out = String::with_capacity(id.len());
    let mut in_separator = false;
    for c in id.chars() {
        let is_separator = matches!(c, ':' | '/' | '_');
        if !is_separator {
            out.push(c.to_ascii_lowercase());
        } else if !in_separator {
            out.push('_');
        }
        in_separator = is_separator;
    }
    out
}

/// Finds the id in `available_ids` (pairs of `(id, name)`) that belongs to a call.
///
/// Tries an exact id match, then a canonical id match, then the call name. The
/// last two only succeed when they identify a single id, so an ambiguous match
/// never pairs a call with the wrong result.
pub fn pair_tool_identity<'a>(
    call_id: &str,
    call_name: &str,
    available_ids: &'a [(&'a str, &'a str)],
) -> Option<&'a str> {
    let by_id = if call_id.trim().is_empty() {
        None
    } else {
        find_by_id(call_id, available_ids)
    };
    by_id.or_else(|| find_by_name(call_name, available_ids))
}

fn find_by_id<'a>(call_id: &str, available_ids: &'a [(&'a str, &'a str)]) -> Option<&'a str> {
    let exact = available_ids
        .iter()
        .map(|(id, _)| *id)
        .find(|id| *id == call_id);
    exact.or_else(|| {
        let wanted = canonical_tool_id(call_id);
        single_id(
            available_ids
                .iter()
                .map(|(id, _)| *id)
                .filter(|id| canonical_tool_id(id) == wanted),
        )
    })
}

fn find_by_name<'a>(call_name: &str, available_ids: &'a [(&'a str, &'a str)]) -> Option<&'a str> {
    let wanted = call_name.trim();
    if wanted.is_empty() {
        return None;
    }
    single_id(
        available_ids
            .iter()
            .filter(|(_, name)| name.trim() == wanted)
            .map(|(id, _)| *id),
    )
}

/// Returns the id if the iterator yields exactly one distinct value.
fn single_id<'a>(mut ids: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let first = ids.next()?;
    ids.all(|id| id == first).then_some(first)
}

/// True if the model stopped without producing anything usable.
pub fn is_blank_stop(
    text: &str,
    reasoning: &str,
    has_tool_calls: bool,
    has_meaningful_provider_data: bool,
) -> bool {
    !has_tool_calls
        && !has_meaningful_provider_data
        && text.trim().is_empty()
        && reasoning.trim().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_id_normalizes_case_space_and_separators() {
        assert_eq!(canonical_tool_id("  Call_ABC "), "call_abc");
        assert_eq!(canonical_tool_id("mcp:server/tool"), "mcp_server_tool");
        assert_eq!(canonical_tool_id("mcp__server__tool"), "mcp_server_tool");
        assert_eq!(canonical_tool_id("a:/__b"), "a_b");
        assert_eq!(canonical_tool_id("   "), "");
    }

    #[test]
    fn canonical_id_keeps_hyphens_and_non_ascii() {
        assert_eq!(canonical_tool_id("call-1"), "call-1");
        assert_eq!(canonical_tool_id("Größe:1"), "größe_1");
    }

    #[test]
    fn canonical_id_is_idempotent() {
        let once = canonical_tool_id("MCP::Server//Tool__1");
        assert_eq!(canonical_tool_id(&once), once);
    }

    #[test]
    fn exact_match_wins_over_canonical_match() {
        let ids = [("CALL_1", "read"), ("call_1", "write")];
        assert_eq!(pair_tool_identity("call_1", "read", &ids), Some("call_1"));
    }

    #[test]
    fn canonical_match_returns_original_id() {
        let ids = [("mcp__fs__1", "read"), ("mcp__fs__2", "read")];
        assert_eq!(
            pair_tool_identity("MCP:fs/2", "read", &ids),
            Some("mcp__fs__2")
        );
    }

    #[test]
    fn ambiguous_canonical_match_is_resolved_by_name_only() {
        let ids = [("call:1", "read"), ("call/1", "write")];
        assert_eq!(pair_tool_identity("call_1", "write", &ids), Some("call/1"));
        assert_eq!(pair_tool_identity("call_1", "other", &ids), None);
    }

    #[test]
    fn unique_name_is_the_last_fallback() {
        let ids = [("a", "read"), ("b", "write")];
        assert_eq!(pair_tool_identity("missing", "write", &ids), Some("b"));
        assert_eq!(pair_tool_identity("", "read", &ids), Some("a"));
    }

    #[test]
    fn ambiguous_or_unknown_name_yields_none() {
        let ids = [("a", "read"), ("b", "read")];
        assert_eq!(pair_tool_identity("missing", "read", &ids), None);
        assert_eq!(pair_tool_identity("missing", "write", &ids), None);
        assert_eq!(pair_tool_identity("missing", "", &ids), None);
        assert_eq!(pair_tool_identity("a", "read", &[]), None);
    }

    #[test]
    fn blank_stop_requires_everything_to_be_empty() {
        assert!(is_blank_stop("", "", false, false));
        assert!(is_blank_stop(" \n\t", "  \r\n", false, false));
        assert!(!is_blank_stop("done", "", false, false));
        assert!(!is_blank_stop("", "thinking", false, false));
        assert!(!is_blank_stop("", "", true, false));
        assert!(!is_blank_stop("", "", false, true));
    }
}
