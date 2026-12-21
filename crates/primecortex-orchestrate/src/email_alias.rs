//! Inbound email sub-address alias routing (`agent+<loop_id>@domain`)
//! so forwarded threads/receipts attach directly to the right `open_loop`.

/// Extract and validate a loop id from an inbound recipient address of the
/// form `local+<loop_id>@domain`. Returns `None` if absent or unsafe.
#[must_use]
pub fn parse_loop_alias(recipient: &str) -> Option<String> {
    let addr = recipient.trim();
    // Strip optional display name `<user+tag@domain>` without string slicing.
    let inner = addr
        .split_once('<')
        .and_then(|(_, rest)| rest.split_once('>').map(|(mid, _)| mid))
        .unwrap_or(addr);
    let (local, domain) = inner.trim().split_once('@')?;
    if domain.is_empty() || domain.contains('@') || domain.contains(char::is_whitespace) {
        return None;
    }
    let (_, tag) = local.split_once('+')?;
    let clean = tag.trim();
    if clean.is_empty() || clean.len() > 64 {
        return None;
    }
    if !clean
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    Some(clean.to_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_safe_loop_aliases_and_rejects_traversal() {
        assert_eq!(
            parse_loop_alias("agent+Vendor_42@example.com"),
            Some("vendor_42".into())
        );
        assert_eq!(
            parse_loop_alias("Assistant <bot+loop-99@mail.example.org>"),
            Some("loop-99".into())
        );
        assert_eq!(parse_loop_alias("agent@example.com"), None);
        assert_eq!(parse_loop_alias("agent+../etc@example.com"), None);
        assert_eq!(parse_loop_alias("agent+a b@example.com"), None);
    }
}
