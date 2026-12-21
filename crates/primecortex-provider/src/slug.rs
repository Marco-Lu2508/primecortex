//! Canonical provider slug normalization eliminating drift between
//! `/health`, `/api/providers`, and historical session rows.

/// Map legacy/short provider slugs to their canonical catalog IDs.
#[must_use]
pub fn canonical_provider_slug(raw: &str) -> &str {
    match raw.trim() {
        "vertex" => "google-vertex",
        "azure-foundry" => "azure",
        other => other,
    }
}

/// Compare two provider slugs after canonical normalization.
#[must_use]
pub fn provider_slugs_equal(a: &str, b: &str) -> bool {
    canonical_provider_slug(a).eq_ignore_ascii_case(canonical_provider_slug(b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_vertex_and_azure_foundry_aliases() {
        assert_eq!(canonical_provider_slug("vertex"), "google-vertex");
        assert_eq!(canonical_provider_slug("google-vertex"), "google-vertex");
        assert_eq!(canonical_provider_slug("azure-foundry"), "azure");
        assert!(provider_slugs_equal("vertex", "google-vertex"));
        assert!(provider_slugs_equal("azure-foundry", "azure"));
        assert!(!provider_slugs_equal("google", "azure"));
    }
}
