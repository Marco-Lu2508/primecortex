//! T57 episodes config: `off|auto|on` (default `auto` = on
//! when episodes exist) plus `episodes_k` / `episodes_tokens`
//! knobs, resolved with the usual flag > env > config >
//! harness layering (see `feedback_cfg` for the pattern).

/// Whether episode retrieval/injection is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EpisodesMode {
    /// Never inject episodes.
    Off,
    /// Inject when episodes exist for the workspace.
    #[default]
    Auto,
    /// Always try to inject (same as auto when none exist).
    On,
}

impl EpisodesMode {
    /// Stable lowercase label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Auto => "auto",
            Self::On => "on",
        }
    }

    /// Parse `off|auto|on` (trimmed, case-insensitive).
    #[must_use]
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value?.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "auto" => Some(Self::Auto),
            "on" => Some(Self::On),
            _ => None,
        }
    }

    /// Whether injection may run (auto/on both allow it;
    /// existence is checked by retrieval returning rows).
    #[must_use]
    pub const fn enabled(self) -> bool {
        !matches!(self, Self::Off)
    }
}
