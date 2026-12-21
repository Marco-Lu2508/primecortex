//! Form-urlencoded request-body helper for REST connectors that require
//! `application/x-www-form-urlencoded` instead of JSON (e.g. Twilio REST API).

/// Encode a flat JSON object as `application/x-www-form-urlencoded` pairs.
/// Non-object bodies or empty objects return an empty vector.
#[must_use]
pub(crate) fn json_object_to_form_pairs(body: &serde_json::Value) -> Vec<(String, String)> {
    let Some(map) = body.as_object() else {
        return Vec::new();
    };
    let mut pairs = Vec::with_capacity(map.len());
    for (k, v) in map {
        let val = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            serde_json::Value::Null => continue,
            other => other.to_string(),
        };
        pairs.push((k.clone(), val));
    }
    pairs
}

/// Apply `body` to `req` using form encoding for Twilio, JSON for all others.
pub(crate) fn apply_request_body(
    req: reqwest::RequestBuilder,
    plugin_id: &str,
    body: &serde_json::Value,
) -> reqwest::RequestBuilder {
    if plugin_id == "twilio" {
        let pairs = json_object_to_form_pairs(body);
        if !pairs.is_empty() {
            return req.form(&pairs);
        }
    }
    req.json(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Bytes;
    use axum::http::{HeaderMap, header};
    use axum::routing::post;
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn twilio_body_posts_form_urlencoded_and_others_stay_json() {
        let seen: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let seen_c = Arc::clone(&seen);
        let app = Router::new().route(
            "/echo",
            post(move |headers: HeaderMap, body: Bytes| {
                let s = Arc::clone(&seen_c);
                async move {
                    let ct = headers
                        .get(header::CONTENT_TYPE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_owned();
                    let raw = String::from_utf8_lossy(&body).into_owned();
                    s.lock().unwrap_or_else(|e| e.into_inner()).push((ct, raw));
                    "ok"
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        let url = format!("http://{addr}/echo");
        let payload = serde_json::json!({
            "From": "+15550001111",
            "To": "+15550002222",
            "Body": "Alert!",
        });
        apply_request_body(client.post(&url), "twilio", &payload)
            .send()
            .await
            .expect("twilio send");
        apply_request_body(client.post(&url), "slack", &payload)
            .send()
            .await
            .expect("json send");

        let rows = seen.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(rows.len(), 2);
        assert!(rows[0].0.contains("application/x-www-form-urlencoded"));
        assert!(rows[0].1.contains("To=%2B15550002222"));
        assert!(rows[0].1.contains("Body=Alert%21"));
        assert!(rows[1].0.contains("application/json"));
        assert!(rows[1].1.contains("\"Body\":\"Alert!\""));
    }
}
