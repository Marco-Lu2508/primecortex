use super::*;

fn resolved(
    browser_lang_env: Option<&str>,
    configured: Option<&str>,
    lc_all: Option<&str>,
    lang: Option<&str>,
) -> BrowserLanguage {
    resolve_browser_language_from(browser_lang_env, configured, lc_all, lang)
}

#[test]
fn resolver_prefers_explicit_env_over_all_other_sources() {
    let lang = resolved(
        Some("fr-FR"),
        Some("de"),
        Some("en_GB.UTF-8"),
        Some("es_ES"),
    );
    assert_eq!(lang.tag(), "fr-FR");
    assert_eq!(lang.lang_arg(), "--lang=fr-FR");
    assert_eq!(
        lang.accept_language(),
        "fr-FR,fr;q=0.9,en-US;q=0.8,en;q=0.7"
    );
}

#[test]
fn resolver_uses_configured_ui_language_before_locale_env() {
    let lang = resolved(None, Some("de"), Some("en_GB.UTF-8"), Some("es_ES"));
    assert_eq!(lang.tag(), "de");
    assert_eq!(lang.accept_language(), "de,en-US;q=0.8,en;q=0.7");
}

#[test]
fn resolver_parses_posix_locale_forms_from_lc_all_then_lang() {
    // de_DE.UTF-8 -> de-DE (the spec's example).
    assert_eq!(
        resolved(None, None, Some("de_DE.UTF-8"), Some("en_US.UTF-8")).tag(),
        "de-DE"
    );
    assert_eq!(
        resolved(None, None, Some("en_US.UTF-8"), Some("de_DE.UTF-8")).tag(),
        "en-US"
    );
    // LC_ALL unset/empty falls through to LANG; @euro suffix stripped.
    assert_eq!(
        resolved(None, None, None, Some("de_DE@euro")).tag(),
        "de-DE"
    );
    assert_eq!(resolved(None, None, Some(""), Some("fr_FR")).tag(), "fr-FR");
    // C/POSIX locales mean "no preference", not a language named C.
    assert_eq!(
        resolved(None, None, Some("C.UTF-8"), Some("POSIX")).tag(),
        "en-US"
    );
    assert_eq!(
        resolved(None, None, Some("C.UTF-8"), Some("es_ES.UTF-8")).tag(),
        "es-ES"
    );
}

#[test]
fn resolver_falls_back_to_en_us_when_nothing_is_set() {
    let lang = resolved(None, None, None, None);
    assert_eq!(lang.tag(), "en-US");
    assert_eq!(lang.lang_arg(), "--lang=en-US");
    // Spec-pinned dedupe for the fallback tag.
    assert_eq!(lang.accept_language(), "en-US,en;q=0.9");
}

#[test]
fn resolver_rejects_junk_and_header_injection_shapes() {
    for junk in [
        "de\r\nAccept-Language: en",
        "de\nX-Injected: 1",
        "de; reflected",
        "de, en",
        "de ",
        "-de",
        "de-",
        "de--DE",
        "d",
        "9lives",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", // 36 chars
        "",
        "   ",
    ] {
        // `de ` trims to a valid `de` in POSIX parsing, so it is the
        // one entry whose expectation differs; handle it explicitly.
        let expected = if junk == "de " { "de" } else { "en-US" };
        assert_eq!(
            resolved(Some(junk), None, None, None).tag(),
            expected,
            "junk candidate {junk:?}"
        );
    }
    // Junk in a higher-priority source falls through to the next
    // valid source instead of poisoning the whole resolution.
    assert_eq!(
        resolved(Some("bad\r\nlang"), None, Some("pt_BR.UTF-8"), None).tag(),
        "pt-BR"
    );
    assert_eq!(
        resolved(None, Some("not a language"), None, Some("ja_JP.UTF-8")).tag(),
        "ja-JP"
    );
}

#[test]
fn resolver_canonicalises_case_and_underscores() {
    assert_eq!(resolved(Some("DE-de"), None, None, None).tag(), "de-DE");
    assert_eq!(resolved(Some("EN-us"), None, None, None).tag(), "en-US");
    assert_eq!(
        resolved(Some("zh_hans_cn"), None, None, None).tag(),
        "zh-Hans-CN"
    );
    assert_eq!(resolved(Some("es-419"), None, None, None).tag(), "es-419");
    assert_eq!(resolved(Some("fr"), None, None, None).tag(), "fr");
}

#[test]
fn accept_language_dedupes_primary_and_fallbacks() {
    // en-US: primary `en` at q=0.9, no repeated en-US/en entries.
    assert_eq!(
        resolved(Some("en-US"), None, None, None).accept_language(),
        "en-US,en;q=0.9"
    );
    // Bare primary: en-US appears once at its quality slot.
    assert_eq!(
        resolved(Some("en"), None, None, None).accept_language(),
        "en,en-US;q=0.8"
    );
    // Non-English regional tag keeps the full spec chain.
    assert_eq!(
        resolved(Some("de-DE"), None, None, None).accept_language(),
        "de-DE,de;q=0.9,en-US;q=0.8,en;q=0.7"
    );
    // English regional variant: `en` deduped, en-US kept once.
    assert_eq!(
        resolved(Some("en-GB"), None, None, None).accept_language(),
        "en-GB,en;q=0.9,en-US;q=0.8"
    );
}
