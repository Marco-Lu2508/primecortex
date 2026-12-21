//! Encode captured CDP screencast JPEG frames into a compact MP4 clip for
//! `PerceptionMode::VideoClip` models (Gemini 4, GPT-6.3 Astra, or any model
//! with `supports_video_input = true`).
//!
//! Shell-free argv invocation of `ffmpeg`; falls back honestly with `Err`
//! when `ffmpeg` is absent or no frames are supplied.

use primecortex_types::{ContentPart, PrimeCortexError, Result};
use std::path::Path;

/// Build safe `ffmpeg` argv turning numbered `frame_%04d.jpg` into a compact H.264 MP4 clip.
#[must_use]
pub fn build_frames_to_mp4_argv(frame_pattern: &str, output_mp4: &str, fps: u8) -> Vec<String> {
    let clamped_fps = fps.clamp(1, 30);
    vec![
        "-nostdin".into(),
        "-y".into(),
        "-framerate".into(),
        clamped_fps.to_string(),
        "-start_number".into(),
        "0".into(),
        "-i".into(),
        frame_pattern.into(),
        "-vf".into(),
        "scale=trunc(iw/2)*2:trunc(ih/2)*2".into(),
        "-c:v".into(),
        "libx264".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-movflags".into(),
        "+faststart".into(),
        output_mp4.into(),
    ]
}

/// Encode `frames` (raw JPEG byte slices) into a temporary MP4 clip using
/// `ffmpeg` and return it as a ready-to-send [`ContentPart::Media`] (`video/mp4`).
pub async fn encode_frames_to_video_part(frames: &[Vec<u8>], fps: u8) -> Result<ContentPart> {
    if frames.is_empty() {
        return Err(PrimeCortexError::InvalidInput(
            "cannot encode empty frame sequence".into(),
        ));
    }
    let dir = std::env::temp_dir().join(format!("pc-clip-{}", uuid::Uuid::new_v4()));
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| PrimeCortexError::Tool(format!("clip temp dir: {e}")))?;

    for (idx, jpeg) in frames.iter().enumerate() {
        let p = dir.join(format!("frame_{idx:04}.jpg"));
        if let Err(e) = tokio::fs::write(&p, jpeg).await {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(PrimeCortexError::Tool(format!("clip write frame: {e}")));
        }
    }
    let pattern = dir.join("frame_%04d.jpg").to_string_lossy().into_owned();
    let out_path = dir.join("clip.mp4");
    let out_str = out_path.to_string_lossy().into_owned();
    let argv = build_frames_to_mp4_argv(&pattern, &out_str, fps);

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.args(&argv).kill_on_drop(true);
    let status = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output()).await;
    let mp4_bytes = match status {
        Ok(Ok(out)) if out.status.success() => match tokio::fs::read(&out_path).await {
            Ok(b) if !b.is_empty() => b,
            Ok(_) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(PrimeCortexError::Tool("ffmpeg produced empty clip".into()));
            }
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&dir).await;
                return Err(PrimeCortexError::Tool(format!("read encoded clip: {e}")));
            }
        },
        Ok(Ok(out)) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(PrimeCortexError::Tool(format!(
                "ffmpeg failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(Err(e)) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(PrimeCortexError::Unsupported(format!(
                "ffmpeg unavailable for VideoClip encoding: {e}"
            )));
        }
        Err(_) => {
            let _ = tokio::fs::remove_dir_all(&dir).await;
            return Err(PrimeCortexError::Tool(
                "ffmpeg VideoClip encode timed out after 60s".into(),
            ));
        }
    };
    let _ = tokio::fs::remove_dir_all(&dir).await;
    let data_base64 = encode_base64_std(&mp4_bytes);
    Ok(ContentPart::Media {
        mime_type: "video/mp4".to_owned(),
        data_base64,
        filename: Some(Path::new("browser-clip.mp4").to_string_lossy().into_owned()),
    })
}

/// Zero-dependency standard base64 encoder.
#[must_use]
pub(crate) fn encode_base64_std(bytes: &[u8]) -> String {
    const TBL: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TBL[(b0 >> 2) as usize] as char);
        out.push(TBL[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if chunk.len() > 1 {
            out.push(TBL[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TBL[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_safe_mp4_argv_and_encodes_base64_cleanly() {
        let argv = build_frames_to_mp4_argv("/tmp/f_%04d.jpg", "/tmp/out.mp4", 60);
        assert_eq!(argv[0], "-nostdin");
        assert!(argv.contains(&"30".to_owned()));
        assert!(argv.contains(&"libx264".to_owned()));
        assert_eq!(encode_base64_std(b"jpeg-bytes-1"), "anBlZy1ieXRlcy0x");
    }
}
