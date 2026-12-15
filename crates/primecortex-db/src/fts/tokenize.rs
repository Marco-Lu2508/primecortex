//! Full-text tokenizer: diacritic folding, splitting on
//! non-alphanumerics, and overlapping bigrams for CJK runs.

use super::fold::fold_text;

/// Is `c` in a CJK script run (Han, Hiragana, Katakana, Hangul)?
fn is_cjk(c: char) -> bool {
    let u = c as u32;
    // Han (incl. Extension A and compatibility ideographs).
    ('\u{4e00}'..='\u{9fff}').contains(&c)
        || ('\u{3400}'..='\u{4dbf}').contains(&c)
        || ('\u{f900}'..='\u{faff}').contains(&c)
        // Hiragana and Katakana (incl. phonetic extensions).
        || ('\u{3040}'..='\u{309f}').contains(&c)
        || ('\u{30a0}'..='\u{30ff}').contains(&c)
        || ('\u{31f0}'..='\u{31ff}').contains(&c)
        // Hangul syllables, Jamo, and compatibility Jamo.
        || ('\u{ac00}'..='\u{d7a3}').contains(&c)
        || ('\u{1100}'..='\u{11ff}').contains(&c)
        || ('\u{3130}'..='\u{318f}').contains(&c)
        || (0x20000..=0x2fa1f).contains(&u)
}

/// Emit a finished CJK run: one unigram for a single char, otherwise
/// overlapping bigrams (no unigrams for longer runs).
fn flush_cjk(run: &[char], out: &mut Vec<String>) {
    match run.len() {
        0 => {}
        1 => out.push(run[0].to_string()),
        _ => {
            for pair in run.windows(2) {
                let mut token = String::with_capacity(pair[0].len_utf8() + pair[1].len_utf8());
                token.push(pair[0]);
                token.push(pair[1]);
                out.push(token);
            }
        }
    }
}

/// Tokenize `text` for indexing or querying (the same function is used
/// for both). The text is Unicode-lowercased and diacritic-folded
/// (`schön` -> `schon`, `Straße` -> `strasse`), then split on
/// non-alphanumeric characters. Runs of Han, Hiragana, Katakana or
/// Hangul characters become overlapping bigrams (a lone CJK char
/// becomes a unigram). Repeated terms repeat in the output, in order.
#[must_use]
pub fn tokenize(text: &str) -> Vec<String> {
    let folded = fold_text(text);
    let mut out: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut cjk: Vec<char> = Vec::new();
    for c in folded.chars() {
        if is_cjk(c) {
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
            cjk.push(c);
        } else if c.is_alphanumeric() {
            flush_cjk(&cjk, &mut out);
            cjk.clear();
            word.push(c);
        } else {
            flush_cjk(&cjk, &mut out);
            cjk.clear();
            if !word.is_empty() {
                out.push(std::mem::take(&mut word));
            }
        }
    }
    flush_cjk(&cjk, &mut out);
    if !word.is_empty() {
        out.push(word);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::tokenize;

    #[test]
    fn folding_and_splitting() {
        assert_eq!(tokenize("Schön, STRASSE!"), ["schon", "strasse"]);
        assert_eq!(tokenize("Straße"), ["strasse"]);
        assert_eq!(tokenize("café naïve"), ["cafe", "naive"]);
        assert_eq!(tokenize("  --  "), Vec::<String>::new());
    }

    #[test]
    fn cjk_bigrams_and_unigram() {
        assert_eq!(tokenize("東京都"), ["東京", "京都"]);
        assert_eq!(tokenize("京都"), ["京都"]);
        assert_eq!(tokenize("京"), ["京"]);
        assert_eq!(tokenize("ab京cd"), ["ab", "京", "cd"]);
    }
}
