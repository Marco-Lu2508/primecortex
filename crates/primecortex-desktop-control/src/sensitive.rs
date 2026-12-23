//! Which steps are sensitive (send, delete, buy, security settings)
//! and must pause for review before they run. Two signals count:
//! the model's own declaration and the text of the control under
//! the pointer or with the focus. Neither alone is trusted.

use crate::{Action, parse_combo};

/// Why a step needs a review pause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitive {
    /// Sending a message, post or order.
    Send,
    /// Deleting something.
    Delete,
    /// Buying or paying.
    Buy,
    /// Changing security or permission settings.
    Security,
}

impl Sensitive {
    /// Stable machine name for the review prompt.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Delete => "delete",
            Self::Buy => "buy",
            Self::Security => "security",
        }
    }

    /// Short English sentence for the review card (the bar localises
    /// from the kind name).
    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::Send => "This step sends something.",
            Self::Delete => "This step deletes something.",
            Self::Buy => "This step buys or pays for something.",
            Self::Security => "This step changes security settings.",
        }
    }
}

const SEND_WORDS: &[&str] = &[
    "send",
    "senden",
    "envoyer",
    "publier",
    "absenden",
    "post",
    "veröffentlichen",
    "publish",
];
const DELETE_WORDS: &[&str] = &[
    "delete",
    "supprimer",
    "löschen",
    "loeschen",
    "remove",
    "entfernen",
    "trash",
];
const BUY_WORDS: &[&str] = &[
    "buy",
    "acheter",
    "payer",
    "commander",
    "kaufen",
    "bestellen",
    "order",
    "pay",
    "bezahlen",
    "checkout",
    "kasse",
];
const SECURITY_WORDS: &[&str] = &[
    "permission",
    "permissions",
    "berechtigung",
    "berechtigungen",
    "autorisation",
    "security",
    "sicherheit",
    "sécurité",
    "allow",
    "erlauben",
    "zulassen",
    "autoriser",
    "firewall",
    "antivirus",
    "2fa",
    "two-factor",
    "authenticator",
];

/// Longer texts are content, not the label of a control.
const MAX_NAME_CHARS: usize = 80;

/// Whole words only: "display" is not "pay", "border" is not "order".
fn contains_word(text: &str, words: &[&str]) -> bool {
    let lower = text.to_lowercase();
    lower
        .split(|c: char| !c.is_alphanumeric() && c != '-')
        .any(|part| words.contains(&part))
}

/// Classify a piece of text (a control name, or the model's note).
#[must_use]
pub fn classify_text(text: &str) -> Option<Sensitive> {
    // The name of a document or a long paragraph is not a button.
    if text.trim().is_empty() || text.chars().count() > MAX_NAME_CHARS {
        return None;
    }
    if contains_word(text, SECURITY_WORDS) {
        return Some(Sensitive::Security);
    }
    if contains_word(text, BUY_WORDS) {
        return Some(Sensitive::Buy);
    }
    if contains_word(text, DELETE_WORDS) {
        return Some(Sensitive::Delete);
    }
    if contains_word(text, SEND_WORDS) {
        return Some(Sensitive::Send);
    }
    None
}

/// Classify the model's own declaration.
#[must_use]
pub fn classify_declared(declared: Option<&str>) -> Option<Sensitive> {
    declared.and_then(classify_text)
}

/// Whether pressed keys commit something (Enter on a focused field
/// sends in most apps; Ctrl+Enter sends in mail clients).
fn keys_sensitive(keys: &str) -> bool {
    let Ok(combo) = parse_combo(keys) else {
        return false;
    };
    // Enter alone, or with Ctrl: the classic send combination.
    combo.codes.contains(&0x0D)
}

/// Classify one action from the declaration and the control text.
/// A click needs a pointing action; typing and keys need the
/// focused control's text.
#[must_use]
pub fn classify(
    action: &Action,
    declared: Option<&str>,
    control_text: Option<&str>,
) -> Option<Sensitive> {
    if let Some(kind) = classify_declared(declared) {
        return Some(kind);
    }
    let text = control_text?;
    match action {
        Action::Click { .. } | Action::Drag { .. } => classify_text(text),
        Action::Type { .. } => None,
        Action::Keys { keys, .. } if keys_sensitive(keys) => classify_text(text),
        Action::Keys { .. } | Action::Move { .. } | Action::Scroll { .. } | Action::Wait { .. } => {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click() -> Action {
        Action::Click {
            x: 1.0,
            y: 1.0,
            button: crate::Button::Left,
            count: 1,
        }
    }

    #[test]
    fn control_text_decides_for_clicks() {
        assert_eq!(
            classify(&click(), None, Some("Send")),
            Some(Sensitive::Send)
        );
        assert_eq!(
            classify(&click(), None, Some("Delete")),
            Some(Sensitive::Delete)
        );
        assert_eq!(
            classify(&click(), None, Some("Buy now")),
            Some(Sensitive::Buy)
        );
        assert_eq!(
            classify(&click(), None, Some("Allow notifications")),
            Some(Sensitive::Security)
        );
        assert_eq!(classify(&click(), None, Some("Bold")), None);
        assert_eq!(classify(&click(), None, None), None);
    }

    #[test]
    fn the_model_declaration_decides_even_without_a_control_name() {
        assert_eq!(
            classify(&click(), Some("send the message"), None),
            Some(Sensitive::Send)
        );
        assert_eq!(
            classify(&click(), Some("delete the file"), Some("Bold")),
            Some(Sensitive::Delete)
        );
    }

    #[test]
    fn enter_in_a_field_is_a_send_but_plain_typing_is_not() {
        let enter = Action::Keys {
            keys: "enter".into(),
            hold_ms: 0,
        };
        assert_eq!(classify(&enter, None, Some("Send")), Some(Sensitive::Send));
        let typed = Action::Type {
            text: "hello".into(),
        };
        assert_eq!(classify(&typed, None, Some("Send")), None);
        assert_eq!(
            classify(&typed, Some("delete it"), None),
            Some(Sensitive::Delete)
        );
    }

    #[test]
    fn words_inside_other_words_do_not_count() {
        for harmless in [
            "Display",
            "Border",
            "Posteingang",
            "Recorder",
            "Swallow",
            "Password",
        ] {
            assert_eq!(classify_text(harmless), None, "{harmless}");
        }
        assert_eq!(classify_text(&"send ".repeat(40)), None);
        assert_eq!(classify_text("Envoyer"), Some(Sensitive::Send));
    }

    #[test]
    fn german_and_french_control_names_count() {
        assert_eq!(classify_text("Senden"), Some(Sensitive::Send));
        assert_eq!(classify_text("Löschen"), Some(Sensitive::Delete));
        assert_eq!(classify_text("Jetzt kaufen"), Some(Sensitive::Buy));
        assert_eq!(classify_text("Berechtigungen"), Some(Sensitive::Security));
    }
}
