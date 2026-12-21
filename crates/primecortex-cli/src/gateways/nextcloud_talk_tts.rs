//! Nextcloud Talk WebDAV upload + OCS share helper for synthesized TTS replies.

use serde_json::json;

use super::nextcloud_talk::NextcloudTalkState;

pub(crate) fn audio_extension_for_mime(mime: &str) -> &'static str {
    match mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/ogg" | "audio/opus" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/flac" => "flac",
        "audio/webm" => "webm",
        _ => "bin",
    }
}

/// Upload synthesized voice audio via WebDAV and share it into `room_token`
/// using the Nextcloud OCS Shares API (`shareType = 10` = Talk conversation).
pub(crate) async fn upload_and_share_voice(
    state: &NextcloudTalkState,
    room_token: &str,
    audio_bytes: &[u8],
    mime: &str,
) -> std::result::Result<String, String> {
    let ext = audio_extension_for_mime(mime);
    let remote_path = format!("/primecortex-tts-{}.{ext}", uuid::Uuid::new_v4());
    let user = state.config.resolved_username();
    let pass = state.config.resolved_app_password();
    let base = state.config.normalized_base_url();

    let dav_url = format!("{base}/remote.php/dav/files/{user}{remote_path}");
    let put_resp = state
        .http
        .put(&dav_url)
        .basic_auth(&user, Some(&pass))
        .header("Content-Type", mime)
        .body(audio_bytes.to_vec())
        .send()
        .await
        .map_err(|e| format!("talk tts upload: {e}"))?;
    if !put_resp.status().is_success() {
        return Err(format!(
            "talk tts upload HTTP {}",
            put_resp.status().as_u16()
        ));
    }

    let share_url = format!("{base}/ocs/v2.php/apps/files_sharing/api/v1/shares");
    let share_resp = state
        .http
        .post(&share_url)
        .basic_auth(&user, Some(&pass))
        .header("OCS-APIRequest", "true")
        .header("Accept", "application/json")
        .json(&json!({
            "shareType": 10,
            "shareWith": room_token,
            "path": remote_path,
        }))
        .send()
        .await
        .map_err(|e| format!("talk tts share: {e}"))?;
    if !share_resp.status().is_success() {
        return Err(format!(
            "talk tts share HTTP {}",
            share_resp.status().as_u16()
        ));
    }
    Ok(remote_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateways::GatewayDriver;
    use crate::gateways::nextcloud_talk::NextcloudTalkConfig;
    use async_trait::async_trait;
    use axum::body::Bytes;
    use axum::extract::Path as AxPath;
    use axum::http::StatusCode;
    use axum::routing::{post, put};
    use axum::{Json, Router};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    struct NoopDriver;
    #[async_trait]
    impl GatewayDriver for NoopDriver {
        async fn run_turn(
            &self,
            _channel_key: &str,
            prompt: &str,
        ) -> std::result::Result<String, String> {
            Ok(prompt.to_owned())
        }
        async fn reset_session(&self, _channel_key: &str) {}
    }

    #[tokio::test]
    async fn uploads_voice_via_webdav_and_shares_to_room_and_reports_errors() {
        type Uploads = Arc<Mutex<Vec<(String, Vec<u8>)>>>;
        let uploaded: Uploads = Arc::new(Mutex::new(Vec::new()));
        let shares: Arc<Mutex<Vec<serde_json::Value>>> = Arc::new(Mutex::new(Vec::new()));
        let up_c = Arc::clone(&uploaded);
        let sh_c = Arc::clone(&shares);
        let app = Router::new()
            .route(
                "/remote.php/dav/files/bot/{file}",
                put(move |AxPath(file): AxPath<String>, body: Bytes| {
                    let up = Arc::clone(&up_c);
                    async move {
                        if file.ends_with(".bin") {
                            return StatusCode::INTERNAL_SERVER_ERROR;
                        }
                        up.lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((file, body.to_vec()));
                        StatusCode::CREATED
                    }
                }),
            )
            .route(
                "/ocs/v2.php/apps/files_sharing/api/v1/shares",
                post(move |Json(payload): Json<serde_json::Value>| {
                    let sh = Arc::clone(&sh_c);
                    async move {
                        sh.lock().unwrap_or_else(|e| e.into_inner()).push(payload);
                        (
                            StatusCode::OK,
                            Json(json!({ "ocs": { "data": { "id": 7 } } })),
                        )
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let cfg = NextcloudTalkConfig {
            base_url: format!("http://{addr}"),
            ocs_api_version: "v1".into(),
            username: "bot".into(),
            app_password: "pw".into(),
            bot_secret: "secret".into(),
            bot_user_id: "bot".into(),
            allowed_rooms: vec!["room1".into()],
            allowed_users: vec![],
            routing_table_path: None,
            enable_tts_replies: true,
            auto_reset_call_status: false,
        };
        let state = NextcloudTalkState::new(cfg, Arc::new(NoopDriver), None);
        let sample = b"ID3-audio-bytes".to_vec();
        let path = upload_and_share_voice(&state, "room1", &sample, "audio/mpeg")
            .await
            .expect("upload and share");
        assert!(path.ends_with(".mp3"));
        {
            let up = uploaded.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(up.len(), 1);
            assert_eq!(up[0].1, sample);
        }
        {
            let sh = shares.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(sh.len(), 1);
            assert_eq!(sh[0]["shareType"], 10);
            assert_eq!(sh[0]["shareWith"], "room1");
            assert_eq!(sh[0]["path"], path);
        }

        let err = upload_and_share_voice(&state, "room1", &sample, "application/octet-stream")
            .await
            .expect_err("500 must fail honestly");
        assert!(err.contains("500"), "err={err}");
    }
}
