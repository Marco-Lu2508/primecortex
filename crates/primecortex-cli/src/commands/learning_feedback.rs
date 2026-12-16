//! `learning verdict --feedback` extraction (T53, split out of
//! `learning.rs` for size): flag/file parsing + the
//! verdict-triggered reflection orchestration.

use primecortex_types::text_utf8::truncate_chars;

/// Extract `--feedback <text>` / `--feedback-file <path>` /
/// `--needs-reflection` from raw verdict args. Feedback-file
/// errors are usage errors naming the path (exit handled by the
/// caller via the returned message).
pub(crate) fn extract_verdict_feedback(args: &[String]) -> Result<(Option<String>, bool), String> {
    let mut feedback: Option<String> = None;
    let mut needs_reflection = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--feedback" => {
                i += 1;
                feedback = args.get(i).cloned();
                if feedback.is_none() {
                    return Err("--feedback requires a value".to_owned());
                }
            }
            "--feedback-file" => {
                i += 1;
                let Some(path) = args.get(i) else {
                    return Err("--feedback-file requires a path".to_owned());
                };
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("--feedback-file {path}: {e}"))?;
                feedback = Some(text);
            }
            "--needs-reflection" => needs_reflection = true,
            _ => {}
        }
        i += 1;
    }
    Ok((
        feedback.map(|f| truncate_chars(&f, 4096).to_owned()),
        needs_reflection,
    ))
}

/// Args with all verdict-feedback tokens (and their values)
/// removed, for the shared flag parser (`--data-dir` survives).
#[must_use]
pub fn strip_verdict_feedback_args(args: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--feedback" | "--feedback-file" => {
                i += 2;
            }
            "--needs-reflection" | "--passed" | "--failed" | "--session" | "--steps" => {
                i += 1;
                if args[i - 1] == "--session" || args[i - 1] == "--steps" {
                    i += 1;
                }
            }
            other => {
                out.push(other.to_owned());
                i += 1;
            }
        }
    }
    out
}
