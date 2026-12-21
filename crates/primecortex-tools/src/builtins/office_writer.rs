//! Pure-Rust document & media output builders (#9, #25).
//!
//! - Safe CSV serialization neutralizing spreadsheet formula injection (`=`, `+`, `-`, `@`).
//! - Clean HTML report rendering with full HTML escaping.
//! - Safe `ffmpeg` clip argument builder (array args only, never shell strings).

use primecortex_types::{PrimeCortexError, Result};

fn sanitize_csv_cell(raw: &str) -> String {
    let trimmed = raw.trim_start();
    let needs_prefix = matches!(
        trimmed.chars().next(),
        Some('=' | '+' | '-' | '@' | '\t' | '\r')
    );
    let safe = if needs_prefix {
        format!("'{raw}")
    } else {
        raw.to_owned()
    };
    if safe.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

/// Serialize rows into RFC 4180 CSV with spreadsheet formula-injection neutralization.
#[must_use]
pub fn render_safe_csv(headers: &[&str], rows: &[Vec<String>]) -> String {
    let mut out = String::new();
    let hdr: Vec<String> = headers.iter().map(|h| sanitize_csv_cell(h)).collect();
    out.push_str(&hdr.join(","));
    out.push('\n');
    for row in rows {
        let cells: Vec<String> = row.iter().map(|c| sanitize_csv_cell(c)).collect();
        out.push_str(&cells.join(","));
        out.push('\n');
    }
    out
}

fn html_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Render a standalone escaped HTML report from a title and `(heading, body)` sections.
#[must_use]
pub fn render_html_report(title: &str, sections: &[(&str, &str)]) -> String {
    let mut body = String::new();
    for (h, text) in sections {
        body.push_str(&format!(
            "<section><h2>{}</h2><p>{}</p></section>\n",
            html_escape(h),
            html_escape(text).replace('\n', "<br/>")
        ));
    }
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{t}</title><style>body{{font-family:system-ui,sans-serif;max-width:760px;margin:2rem auto;line-height:1.5;color:#111}}h1{{border-bottom:1px solid #ddd;padding-bottom:.4rem}}section{{margin:1.25rem 0}}</style></head><body><h1>{t}</h1>\n{body}</body></html>\n",
        t = html_escape(title)
    )
}

/// Build safe argv for clipping an audio/video file with `ffmpeg` (zero shell interpolation).
pub fn build_ffmpeg_clip_args(
    input: &str,
    output: &str,
    start_secs: u32,
    duration_secs: u32,
    codec: &str,
) -> Result<Vec<String>> {
    if input.starts_with('-') || output.starts_with('-') || input.is_empty() || output.is_empty() {
        return Err(PrimeCortexError::Tool(
            "invalid ffmpeg input/output path".into(),
        ));
    }
    if duration_secs == 0 || duration_secs > 3600 {
        return Err(PrimeCortexError::Tool(
            "clip duration must be between 1 and 3600 seconds".into(),
        ));
    }
    if !matches!(codec, "copy" | "libx264" | "libopus" | "aac") {
        return Err(PrimeCortexError::Tool(format!(
            "unsupported ffmpeg codec `{codec}`"
        )));
    }
    Ok(vec![
        "-nostdin".into(),
        "-y".into(),
        "-ss".into(),
        start_secs.to_string(),
        "-i".into(),
        input.into(),
        "-t".into(),
        duration_secs.to_string(),
        "-c".into(),
        codec.into(),
        output.into(),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn neutralizes_csv_formulas_escapes_html_and_validates_ffmpeg_args() {
        let csv = render_safe_csv(&["Item", "Formula"], &[vec!["a,b".into(), "=1+1".into()]]);
        assert!(csv.contains("\"a,b\",'=1+1\n"));

        let html = render_html_report("Q4 <Report>", &[("Note", "<script>alert(1)</script>")]);
        assert!(!html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));

        let args = build_ffmpeg_clip_args("in.mp4", "out.mp4", 5, 10, "libx264").expect("args");
        assert_eq!(args[0], "-nostdin");
        assert!(build_ffmpeg_clip_args("-evil", "out.mp4", 0, 5, "copy").is_err());
        assert!(build_ffmpeg_clip_args("in.mp4", "out.mp4", 0, 5, "rm").is_err());
    }
}
