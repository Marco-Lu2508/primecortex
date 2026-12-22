//! Key names to Windows virtual-key codes.

use crate::{ControlError, Result};

/// Keys pressed in order and released in reverse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyCombo {
    pub codes: Vec<u16>,
}

fn code(name: &str) -> Option<u16> {
    Some(match name {
        "ctrl" | "control" | "strg" => 0x11,
        "shift" => 0x10,
        "alt" => 0x12,
        "win" | "meta" | "super" | "cmd" => 0x5B,
        "enter" | "return" => 0x0D,
        "esc" | "escape" => 0x1B,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "delete" | "del" => 0x2E,
        "insert" => 0x2D,
        "home" => 0x24,
        "end" => 0x23,
        "pageup" => 0x21,
        "pagedown" => 0x22,
        "left" => 0x25,
        "up" => 0x26,
        "right" => 0x27,
        "down" => 0x28,
        "printscreen" => 0x2C,
        "plus" => 0xBB,
        "comma" => 0xBC,
        "minus" => 0xBD,
        "period" => 0xBE,
        _ => {
            let mut chars = name.chars();
            match (chars.next(), chars.next()) {
                (Some(c), None) if c.is_ascii_alphanumeric() => {
                    return Some(c.to_ascii_uppercase() as u16);
                }
                (Some('f'), Some(_)) => {}
                _ => return None,
            }
            let n: u16 = name.strip_prefix('f')?.parse().ok()?;
            return (1..=24).contains(&n).then(|| 0x6F + n);
        }
    })
}

/// Keys that need the extended flag to not act as numpad keys.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn is_extended(code: u16) -> bool {
    matches!(code, 0x21..=0x28 | 0x2C..=0x2E | 0x5B)
}

/// Parse `ctrl+shift+t`. At most five keys, each only once.
pub fn parse_combo(text: &str) -> Result<KeyCombo> {
    let mut codes = Vec::new();
    for part in text.split('+') {
        let name = part.trim().to_ascii_lowercase();
        let code =
            code(&name).ok_or_else(|| ControlError::Invalid(format!("unknown key {name:?}")))?;
        if codes.contains(&code) {
            return Err(ControlError::Invalid(format!("{name:?} appears twice")));
        }
        codes.push(code);
    }
    if codes.len() > 5 {
        return Err(ControlError::Invalid("too many keys".into()));
    }
    Ok(KeyCombo { codes })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn combos_map_to_virtual_keys() {
        let codes = |s: &str| parse_combo(s).map(|c| c.codes).ok();
        assert_eq!(codes("Ctrl + Shift+t"), Some(vec![0x11, 0x10, 0x54]));
        assert_eq!(codes("f"), Some(vec![0x46]));
        assert_eq!(codes("F5"), Some(vec![0x74]));
        assert_eq!(codes("alt+f4"), Some(vec![0x12, 0x73]));
        for bad in [
            "",
            "ctrl+",
            "f25",
            "ctrl+ctrl",
            "ü",
            "ctrl+shift+alt+win+a+b",
        ] {
            assert_eq!(codes(bad), None, "{bad}");
        }
    }
}
