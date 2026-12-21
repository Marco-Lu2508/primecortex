//! Telegram inline-keyboard buttons, message editing, and callback-query
//! parsing for 1-click approval cards and live reply updates.

use super::client::{ApiError, TelegramClient};
use serde::{Deserialize, Serialize};

/// One inline keyboard button shown below a Telegram message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InlineButton {
    pub text: String,
    pub callback_data: String,
}

/// Parsed 1-click approval action from Telegram inline button `callback_data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallbackAction {
    Approve(String),
    Dismiss(String),
    Snooze(String),
    Unknown(String),
}

/// Parse `approve:<id>`, `dismiss:<id>`, or `snooze:<id>` button payloads.
#[must_use]
pub fn parse_callback_action(data: &str) -> CallbackAction {
    let trimmed = data.trim();
    if let Some(id) = trimmed.strip_prefix("approve:") {
        CallbackAction::Approve(id.trim().to_owned())
    } else if let Some(id) = trimmed.strip_prefix("dismiss:") {
        CallbackAction::Dismiss(id.trim().to_owned())
    } else if let Some(id) = trimmed.strip_prefix("snooze:") {
        CallbackAction::Snooze(id.trim().to_owned())
    } else {
        CallbackAction::Unknown(trimmed.to_owned())
    }
}

/// One parsed `callback_query` update delivered when a user taps a button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallbackQuery {
    pub update_id: i64,
    pub id: String,
    pub chat_id: i64,
    pub message_id: i64,
    pub user_id: Option<i64>,
    pub data: String,
}

/// Extract all `callback_query` updates from a `getUpdates` JSON response.
#[must_use]
pub fn parse_callback_queries(body: &str) -> Vec<CallbackQuery> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(body) else {
        return Vec::new();
    };
    let Some(items) = val.get("result").and_then(serde_json::Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items {
        let Some(update_id) = item.get("update_id").and_then(serde_json::Value::as_i64) else {
            continue;
        };
        let Some(cq) = item.get("callback_query") else {
            continue;
        };
        let (Some(id), Some(data)) = (
            cq.get("id").and_then(serde_json::Value::as_str),
            cq.get("data").and_then(serde_json::Value::as_str),
        ) else {
            continue;
        };
        let msg = cq.get("message");
        let Some(chat_id) = msg
            .and_then(|m| m.get("chat"))
            .and_then(|c| c.get("id"))
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        let Some(message_id) = msg
            .and_then(|m| m.get("message_id"))
            .and_then(serde_json::Value::as_i64)
        else {
            continue;
        };
        let user_id = cq
            .get("from")
            .and_then(|f| f.get("id"))
            .and_then(serde_json::Value::as_i64);
        out.push(CallbackQuery {
            update_id,
            id: id.to_owned(),
            chat_id,
            message_id,
            user_id,
            data: data.to_owned(),
        });
    }
    out
}

impl TelegramClient {
    /// Send a message with inline keyboard button rows (e.g. Approve / Dismiss / Snooze).
    pub async fn send_message_with_buttons(
        &self,
        chat_id: i64,
        text: &str,
        rows: &[Vec<InlineButton>],
    ) -> Result<(), ApiError> {
        let body = serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "reply_markup": {
                "inline_keyboard": rows,
            },
        });
        self.post_method_with_retry("sendMessage", &body).await
    }

    /// Edit an existing bot message (used for streaming or updating approval card state).
    pub async fn edit_message_text(
        &self,
        chat_id: i64,
        message_id: i64,
        text: &str,
    ) -> Result<(), ApiError> {
        let body = serde_json::json!({
            "chat_id": chat_id,
            "message_id": message_id,
            "text": text,
        });
        self.post_method_with_retry("editMessageText", &body).await
    }

    /// Acknowledge an inline button press so Telegram stops showing the spinner.
    pub async fn answer_callback_query(
        &self,
        callback_query_id: &str,
        text: Option<&str>,
    ) -> Result<(), ApiError> {
        let mut body = serde_json::json!({ "callback_query_id": callback_query_id });
        if let Some(t) = text {
            body["text"] = serde_json::json!(t);
        }
        self.post_method_with_retry("answerCallbackQuery", &body)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[test]
    fn parses_callback_queries_from_get_updates() {
        let raw = r#"{
            "ok": true,
            "result": [
                {
                    "update_id": 77,
                    "callback_query": {
                        "id": "cq-1",
                        "from": { "id": 123 },
                        "message": { "message_id": 9, "chat": { "id": 456 } },
                        "data": "approve:card-1"
                    }
                }
            ]
        }"#;
        let parsed = parse_callback_queries(raw);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].update_id, 77);
        assert_eq!(parsed[0].chat_id, 456);
        assert_eq!(parsed[0].message_id, 9);
        assert_eq!(parsed[0].user_id, Some(123));
        assert_eq!(parsed[0].data, "approve:card-1");
    }

    #[tokio::test]
    async fn sends_buttons_edits_message_and_answers_callback() {
        let seen: Arc<Mutex<Vec<(String, serde_json::Value)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let mk = |name: &'static str| {
            let s = Arc::clone(&seen_c);
            post(move |Json(b): Json<serde_json::Value>| {
                let s = Arc::clone(&s);
                async move {
                    s.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push((name.to_owned(), b));
                    Json(serde_json::json!({ "ok": true, "result": {} }))
                }
            })
        };
        let app = Router::new()
            .route("/botTOK/sendMessage", mk("sendMessage"))
            .route("/botTOK/editMessageText", mk("editMessageText"))
            .route("/botTOK/answerCallbackQuery", mk("answerCallbackQuery"));
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = TelegramClient::new(format!("http://{addr}"), "TOK");
        client
            .send_message_with_buttons(
                42,
                "Deploy?",
                &[vec![InlineButton {
                    text: "Approve".into(),
                    callback_data: "approve:1".into(),
                }]],
            )
            .await
            .expect("send buttons");
        client
            .edit_message_text(42, 9, "Approved")
            .await
            .expect("edit");
        client
            .answer_callback_query("cq-1", Some("Done"))
            .await
            .expect("answer");

        let log = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(log.len(), 3);
        assert_eq!(
            log[0].1["reply_markup"]["inline_keyboard"][0][0]["callback_data"],
            "approve:1"
        );
        assert_eq!(log[1].1["message_id"], 9);
        assert_eq!(log[2].1["callback_query_id"], "cq-1");
    }
}
