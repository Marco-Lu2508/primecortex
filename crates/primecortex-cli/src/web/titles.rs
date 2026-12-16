//! Session title derivation (smart/AI titles) and the turn
//! persistence sink that applies them.

use super::*;

/// Derive an immediate, readable zero-cost chat title from the user's first message
/// (cleans URLs like `https://www.schlaukopf.de/...` and filler verbs like `Öffne mal`).
#[must_use]
pub fn derive_smart_title(raw: &str) -> String {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        return String::new();
    }
    // Extract domain + last meaningful path segment if the prompt contains an http(s) URL.
    let mut url_domain: Option<String> = None;
    let mut url_topic: Option<String> = None;
    let mut non_url_words: Vec<&str> = Vec::new();
    for tok in cleaned.split_whitespace() {
        let stripped =
            tok.trim_matches(|c: char| matches!(c, '(' | ')' | '<' | '>' | '"' | '\'' | ',' | ';'));
        if stripped.starts_with("http://") || stripped.starts_with("https://") {
            let after_scheme = stripped
                .trim_start_matches("https://")
                .trim_start_matches("http://");
            let mut parts = after_scheme.splitn(2, '/');
            let host = parts.next().unwrap_or_default().trim_start_matches("www.");
            if let Some(dom) = host.split('.').next().filter(|s| !s.is_empty()) {
                let mut chs = dom.chars();
                if let Some(first) = chs.next() {
                    url_domain = Some(format!("{}{}", first.to_uppercase(), chs.as_str()));
                }
            }
            if let Some(path) = parts.next() {
                let seg = path
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .split('/')
                    .rev()
                    .find(|s| s.len() >= 3 && !s.chars().all(|c| c.is_ascii_digit()));
                if let Some(s) = seg {
                    let pretty = s.replace(['-', '_'], " ");
                    let mut chs = pretty.chars();
                    if let Some(first) = chs.next() {
                        url_topic = Some(format!("{}{}", first.to_uppercase(), chs.as_str()));
                    }
                }
            }
        } else {
            non_url_words.push(tok);
        }
    }

    // If there's a quoted phrase (e.g. `"Ableitung und Steigung"` or `"Rust lang"`), prefer it!
    let quoted = cleaned
        .split('"')
        .nth(1)
        .or_else(|| cleaned.split('„').nth(1).and_then(|s| s.split('“').next()))
        .map(str::trim)
        .filter(|s| s.len() >= 2 && s.len() <= 36);

    if let Some(dom) = url_domain {
        let title = if let Some(q) = quoted {
            format!("{dom} · {q}")
        } else if let Some(topic) = url_topic {
            format!("{dom} · {topic}")
        } else {
            dom
        };
        return truncate_title(&title, 48);
    }

    // Strip casual leading filler words for concise readability.
    let mut rest = non_url_words.join(" ");
    for prefix in [
        "kannst du bitte ",
        "kannst du mal ",
        "kannst du ",
        "bitte ",
        "please ",
        "can you ",
        "öffne mal ",
        "mach mal ",
    ] {
        if rest.to_lowercase().starts_with(prefix) && rest.len() > prefix.len() + 3 {
            // FIXED (T50): `to_lowercase` copy + `rest[prefix.len()..]`
            // assumed boundary `prefix.len()` on the original — an
            // umlaut prefix (`öffne mal `) matched on the copy can
            // misalign. `strip_prefix` on the original is safe.
            if let Some(stripped) = rest.strip_prefix(prefix) {
                rest = stripped.trim().to_owned();
            }
            break;
        }
    }
    let mut chs = rest.chars();
    let capitalized = match chs.next() {
        Some(f) => format!("{}{}", f.to_uppercase(), chs.as_str()),
        None => rest,
    };
    truncate_title(&capitalized, 48)
}

pub(crate) fn truncate_title(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim().trim_matches(|c: char| {
        matches!(
            c,
            '"' | '\'' | '„' | '“' | '*' | '`' | '.' | ':' | '!' | '?'
        )
    });
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    let cut: String = trimmed.chars().take(max_chars).collect();
    match cut.rfind(' ') {
        // SAFETY-UTF8: `idx` is a boundary in `cut` per `rfind` on it.
        #[allow(clippy::string_slice)]
        Some(idx) if idx > max_chars / 2 => cut[..idx].trim_end().to_owned(),
        _ => cut,
    }
}

/// Non-blocking background AI chat-title generator:
/// generates a crisp 2-5 word title after Turn 1 without slowing down the chat response.
pub(crate) fn spawn_ai_session_title(
    provider: Arc<dyn Provider>,
    store: Arc<SessionStore>,
    session_id: SessionId,
    user_text: String,
    assistant_text: String,
) {
    tokio::spawn(async move {
        use futures::StreamExt;
        use primecortex_provider::{CompletionRequest, ProviderEvent};

        let user_short: String = user_text.chars().take(320).collect();
        let prompt = format!(
            "User: {user_short}\nAssistant: {assistant_text}\n\nTitle (2-5 words, same language, no quotes, no URL):"
        );
        let req = CompletionRequest {
            system: "Write a concise 2 to 5 word chat sidebar title in the same language as the user. Output ONLY the title text — no quotes, no markdown, no URLs, no trailing period.".to_owned(),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            reasoning_effort: "low".to_owned(),
            max_tokens: Some(1024),
            response_format: None,
        };
        let Ok(Ok(mut stream)) =
            tokio::time::timeout(Duration::from_secs(20), provider.stream(req)).await
        else {
            return;
        };
        let mut raw = String::new();
        while let Ok(Some(item)) =
            tokio::time::timeout(Duration::from_secs(15), stream.next()).await
        {
            if let Ok(ProviderEvent::TextDelta(t)) = item {
                raw.push_str(&t);
                if raw.len() > 120 {
                    break;
                }
            }
        }
        let first_line = raw
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or_default();
        let clean = truncate_title(first_line, 52);
        if clean.chars().count() < 3
            || clean.to_lowercase().contains("http://")
            || clean.to_lowercase().contains("https://")
        {
            return;
        }
        if let Ok((mut sess, msgs)) = store.load(session_id) {
            sess.title = Some(clean);
            // E19: re-save through the shared blob strip so a
            // Keep-policy store cannot resurrect a transient blob.
            let clean_msgs = crate::strip_transient_vision_blobs(&msgs);
            let _ = store.save(&sess, &clean_msgs);
        }
    });
}

pub(crate) struct WebPersistSink {
    pub(crate) store: Arc<SessionStore>,
    pub(crate) session: Session,
}

impl SessionSink for WebPersistSink {
    fn on_turn(
        &self,
        _session_id: SessionId,
        history: &[Message],
        _steps: usize,
    ) -> primecortex_types::Result<()> {
        let mut s = self.session.clone();
        // Always preserve an existing AI-generated or user-renamed title first!
        if let Ok((existing, _)) = self.store.load(s.id) {
            s.created_at = existing.created_at;
            if existing.title.is_some() {
                s.title = existing.title;
            }
        } else {
            s.created_at = chrono::Utc::now().timestamp();
        }
        if s.title.is_none()
            && let Some(first) = history.iter().find(|m| m.role == Role::User)
        {
            let title = derive_smart_title(&first.plain_text());
            if !title.is_empty() {
                s.title = Some(title);
            }
        }
        s.updated_at = chrono::Utc::now().timestamp();
        s.state = SessionState::Idle;
        // Strip transient base64 vision screenshot blobs before
        // writing session history to disk (shared E19 helper, also
        // used by the TUI and CLI sinks).
        let clean_history = crate::strip_transient_vision_blobs(history);
        self.store.save(&s, &clean_history)
    }
}
