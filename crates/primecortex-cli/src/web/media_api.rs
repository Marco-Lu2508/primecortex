//! Web Media API endpoints (all behind `token_gate`):
//! - `GET  /api/media/artifacts/{session_id}/{filename}` — path-traversal-guarded artifact serving
//! - `POST /api/media/tts` — cloud TTS synthesis (Google Vertex/Gemini + Azure/OpenAI)
//! - `POST /api/media/stt` — cloud STT transcription for Push-to-Talk mic audio

use super::{WebState, err_json};
use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxPath, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use primecortex_tools::builtins::media_suite::{
    MediaModelsConfig, media_artifacts_root, media_b64_decode, media_b64_encode,
    resolve_media_artifact, synthesize_cloud_tts, transcribe_cloud_stt,
};
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::Arc;

fn artifacts_base_dir(state: &WebState) -> PathBuf {
    state
        .data_dir
        .clone()
        .unwrap_or_else(|| PathBuf::from(&state.cwd))
}

/// `GET /api/media/artifacts/{session_id}/{filename}` — serve generated session media safely.
pub(super) async fn get_media_artifact_handler(
    State(state): State<Arc<WebState>>,
    AxPath((session_id, filename)): AxPath<(String, String)>,
) -> Response {
    let root = media_artifacts_root(&artifacts_base_dir(&state));
    let (path, mime) = match resolve_media_artifact(&root, &session_id, &filename) {
        Ok(pair) => pair,
        Err(primecortex_types::PrimeCortexError::InvalidInput(msg)) => {
            return err_json(StatusCode::BAD_REQUEST, &msg).into_response();
        }
        Err(_) => {
            // Also check cwd-relative media-artifacts if data_dir differs from cwd.
            let cwd_root = media_artifacts_root(&PathBuf::from(&state.cwd));
            match resolve_media_artifact(&cwd_root, &session_id, &filename) {
                Ok(pair) => pair,
                Err(primecortex_types::PrimeCortexError::InvalidInput(msg)) => {
                    return err_json(StatusCode::BAD_REQUEST, &msg).into_response();
                }
                Err(e) => {
                    return err_json(StatusCode::NOT_FOUND, &e.to_string()).into_response();
                }
            }
        }
    };

    let bytes = match tokio::fs::read(&path).await {
        Ok(b) => b,
        Err(e) => {
            return err_json(StatusCode::NOT_FOUND, &format!("read media artifact: {e}"))
                .into_response();
        }
    };

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, mime)
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header("X-Content-Type-Options", "nosniff")
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

#[derive(Debug, Deserialize)]
pub(super) struct WebTtsRequest {
    pub text: String,
    #[serde(default)]
    pub voice: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

/// `POST /api/media/tts` — synthesize speech for the chat "Vorlesen" button.
pub(super) async fn post_media_tts_handler(
    Json(body): Json<WebTtsRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let text = body.text.trim();
    if text.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "text is required"));
    }
    let capped: String = text.chars().take(4000).collect();
    let (mime, bytes, model_used, backend_used) = synthesize_cloud_tts(
        &capped,
        body.voice.as_deref(),
        body.model.as_deref(),
        body.backend.as_deref(),
    )
    .await
    .map_err(|e| err_json(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()))?;

    let b64 = media_b64_encode(&bytes);
    Ok(Json(serde_json::json!({
        "mime_type": mime,
        "data_base64": b64,
        "model": model_used,
        "backend": backend_used,
    })))
}

#[derive(Debug, Deserialize)]
pub(super) struct WebSttRequest {
    pub data_base64: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
}

/// `POST /api/media/stt` — transcribe Push-to-Talk microphone audio into chat text.
pub(super) async fn post_media_stt_handler(
    Json(body): Json<WebSttRequest>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let raw_b64 = body
        .data_base64
        .split_once(";base64,")
        .map_or(body.data_base64.as_str(), |(_, rhs)| rhs)
        .trim();
    if raw_b64.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "data_base64 is required"));
    }
    let bytes = media_b64_decode(raw_b64)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &format!("invalid base64: {e}")))?;
    let mime = body
        .mime_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("audio/webm");
    let (transcript, model_used, backend_used) =
        transcribe_cloud_stt(&bytes, mime, body.model.as_deref(), body.backend.as_deref())
            .await
            .map_err(|e| err_json(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()))?;

    Ok(Json(serde_json::json!({
        "text": transcript,
        "model": model_used,
        "backend": backend_used,
    })))
}

/// `GET /api/media/config` — return user-configured dynamic media & live model overrides.
pub(super) async fn get_media_config_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let cfg = state
        .data_dir
        .as_deref()
        .map(MediaModelsConfig::load)
        .unwrap_or_default();
    Json(serde_json::json!({
        "ok": true,
        "config": cfg,
    }))
}

/// `POST /api/media/config` — persist dynamic media & live model overrides (`0o600`).
pub(super) async fn set_media_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<MediaModelsConfig>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = state
        .data_dir
        .as_deref()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "data_dir not configured"))?;
    body.save(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "config": body,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::web::{ApprovalHub, TurnRunner, TurnUiEvent, WebState, router};
    use primecortex_core::{SessionStore, TurnOutcome};
    use primecortex_provider::Usage;
    use primecortex_types::{Message, SessionId};
    use std::pin::Pin;
    use tokio::net::TcpListener;

    struct NoopRunner;
    impl TurnRunner for NoopRunner {
        fn run_turn<'a>(
            &'a self,
            _session_id: SessionId,
            _history: &'a mut Vec<Message>,
            _text: String,
            _events: tokio::sync::mpsc::Sender<TurnUiEvent>,
            _approvals: Arc<ApprovalHub>,
            _cwd: &'a str,
            _persist: bool,
        ) -> Pin<
            Box<
                dyn std::future::Future<Output = std::result::Result<TurnOutcome, String>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Ok(TurnOutcome {
                    text: "ok".into(),
                    tools_run: vec![],
                    steps: 1,
                    finished_cleanly: true,
                    usage: Usage::default(),
                    cancelled: false,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge: false,
                    stall_would_abort: false,
                    budget_exhausted: false,
                    persist_error: false,
                    output_truncated: false,
                    degenerate_output: false,
                    runaway: primecortex_core::RunawayTelemetry::default(),
                })
            })
        }
    }

    #[tokio::test]
    async fn media_artifact_route_enforces_token_gate_and_blocks_traversal() {
        let tmp = std::env::temp_dir().join(format!("pc-media-api-{}", uuid::Uuid::new_v4()));
        let sess_dir = tmp.join("media-artifacts").join("sess-1");
        std::fs::create_dir_all(&sess_dir).expect("mkdir");
        std::fs::write(sess_dir.join("clip.mp4"), b"MP4BYTES").expect("write");

        let store = Arc::new(SessionStore::in_memory().expect("store"));
        let state = Arc::new(
            WebState::new(
                store,
                Arc::new(NoopRunner),
                "fake",
                "fake",
                Some("media-secret".into()),
                tmp.to_string_lossy(),
            )
            .with_data_dir(tmp.clone()),
        );
        let app = router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = reqwest::Client::new();
        // 1. Unauthenticated -> 401
        let unauth = client
            .get(format!("http://{addr}/api/media/artifacts/sess-1/clip.mp4"))
            .send()
            .await
            .expect("send");
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

        // 2. Authenticated valid artifact -> 200 video/mp4 + nosniff
        let ok = client
            .get(format!("http://{addr}/api/media/artifacts/sess-1/clip.mp4"))
            .bearer_auth("media-secret")
            .send()
            .await
            .expect("send");
        assert_eq!(ok.status(), StatusCode::OK);
        assert_eq!(
            ok.headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("video/mp4")
        );
        assert_eq!(
            ok.headers()
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
        assert_eq!(ok.bytes().await.expect("bytes").as_ref(), b"MP4BYTES");

        // 3. Traversal attempt -> 400 Bad Request
        let bad = client
            .get(format!(
                "http://{addr}/api/media/artifacts/sess-1/..%2F..%2Fetc%2Fpasswd"
            ))
            .bearer_auth("media-secret")
            .send()
            .await
            .expect("send");
        assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

        srv.abort();
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
