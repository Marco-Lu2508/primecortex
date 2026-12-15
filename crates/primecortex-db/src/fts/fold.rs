//! Diacritic folding table for the full-text tokenizer.
//!
//! Operates on already-lowercased characters: Latin-1 Supplement and
//! Latin Extended-A letters map to their base ASCII form (with the
//! multi-char expansions `ß` -> `ss`, `æ` -> `ae`, `œ` -> `oe`,
//! `þ` -> `th`, `ĳ` -> `ij`). Combining diacritical marks
//! (U+0300..=U+036F) are dropped, so decomposed spellings such as
//! `e` + combining acute fold like precomposed `é`.

/// Fold one lowercased char into `out` (base form, expansion, or the
/// char itself when it has no folding).
pub(crate) fn fold_into(c: char, out: &mut String) {
    match fold_char(c) {
        Some(folded) => out.push_str(folded),
        None => out.push(c),
    }
}

/// Lowercase `text` (Unicode) and fold every char.
pub(crate) fn fold_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        for lc in c.to_lowercase() {
            fold_into(lc, &mut out);
        }
    }
    out
}

/// Folding for one lowercased char; `None` keeps the char itself.
/// A `Some("")` drops the char (combining marks).
fn fold_char(c: char) -> Option<&'static str> {
    Some(match c {
        // Latin-1 Supplement (lowercase forms; uppercase reaches here
        // already lowercased by `fold_text`).
        'à'..='å' => "a",
        'æ' => "ae",
        'ç' => "c",
        'è'..='ë' => "e",
        'ì'..='ï' => "i",
        'ð' => "d",
        'ñ' => "n",
        'ò'..='ö' => "o",
        'ø' => "o",
        'ù'..='ü' => "u",
        'ý' | 'ÿ' => "y",
        'þ' => "th",
        'ß' => "ss",
        // Latin Extended-A, a through l (lowercase forms).
        'ā' | 'ă' | 'ą' => "a",
        'ć' | 'ĉ' | 'ċ' | 'č' => "c",
        'ď' | 'đ' => "d",
        'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => "e",
        'ĝ' | 'ğ' | 'ġ' | 'ģ' => "g",
        'ĥ' | 'ħ' => "h",
        'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => "i",
        'ĳ' => "ij",
        'ĵ' => "j",
        'ķ' => "k",
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => "l",
        // Latin Extended-A, n through z (lowercase forms).
        'ń' | 'ņ' | 'ň' | 'ŋ' => "n",
        'ō' | 'ŏ' | 'ő' => "o",
        'œ' => "oe",
        'ŕ' | 'ŗ' | 'ř' => "r",
        'ś' | 'ŝ' | 'ş' | 'š' | 'ſ' => "s",
        'ţ' | 'ť' | 'ŧ' => "t",
        'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => "u",
        'ŵ' => "w",
        'ŷ' => "y",
        'ź' | 'ż' | 'ž' => "z",
        '\u{0300}'..='\u{036f}' => "",
        _ => return None,
    })
}
