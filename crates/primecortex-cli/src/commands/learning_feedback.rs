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
            "--needs-reflection" | "--passed" | "--failed" | "--session" | "--steps"
            | "--outcome" => {
                i += 1;
                if matches!(args[i - 1].as_str(), "--session" | "--steps" | "--outcome") {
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

/// Parsed `learning verdict` inputs (session/steps/outcome +
/// T53 feedback), or the usage-error message to print (exit 2).
pub(crate) struct VerdictArgs {
    /// Session id.
    pub session_id: String,
    /// Caller outcome (`None` = unknown, T54).
    pub outcome: Option<bool>,
    /// Steps, when reported.
    pub steps: Option<i64>,
    /// Feedback text (capped), when reported.
    pub feedback: Option<String>,
    /// Explicit reflection request.
    pub needs_reflection: bool,
}

/// Parse raw verdict args (extracted from `learning.rs` for the
/// size cap). `--data-dir` and other shared flags survive in
/// the returned `rest` for `parse_flags`.
pub(crate) fn parse_verdict_args(
    args: &[String],
) -> std::result::Result<(VerdictArgs, Vec<String>), String> {
    let passed_flag = args.iter().any(|a| a == "--passed");
    let failed_flag = args.iter().any(|a| a == "--failed");
    let unknown_flag = args.iter().any(|a| a == "--outcome");
    let mut outcome_word: Option<String> = None;
    if unknown_flag {
        let mut i = 0;
        while i + 1 < args.len() {
            if args[i] == "--outcome" {
                outcome_word = Some(args[i + 1].clone());
            }
            i += 1;
        }
    }
    let mut session_id: Option<String> = None;
    let mut steps: Option<i64> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--session" => {
                i += 1;
                session_id = args.get(i).cloned();
            }
            "--steps" => {
                i += 1;
                steps = args.get(i).and_then(|v| v.parse().ok());
                if steps.is_none() {
                    return Err("--steps requires a non-negative integer".to_owned());
                }
            }
            _ => {}
        }
        i += 1;
    }
    let session_id = match session_id {
        Some(s) if !s.trim().is_empty() => s,
        _ => {
            return Err(
                "usage: primecortex learning verdict --session <id> (--passed|--failed) \
                 [--steps N] [--feedback TEXT|--feedback-file PATH] [--needs-reflection] \
                 [--data-dir DIR]"
                    .to_owned(),
            );
        }
    };
    let outcome: Option<bool> = match (passed_flag, failed_flag, outcome_word.as_deref()) {
        (true, false, None) => Some(true),
        (false, true, None) => Some(false),
        (false, false, Some("unknown")) => None,
        (false, false, None) => None,
        _ => {
            return Err(
                "pass exactly one of --passed / --failed / --outcome unknown\nusage: \
                 primecortex learning verdict --session <id> (--passed|--failed|\
                 --outcome unknown) [--steps N] [--feedback TEXT|--feedback-file PATH] \
                 [--needs-reflection] [--data-dir DIR]"
                    .to_owned(),
            );
        }
    };
    if steps.is_some_and(|s| s < 0) {
        return Err("--steps must be >= 0".to_owned());
    }
    let (feedback, needs_reflection) = extract_verdict_feedback(args)?;
    let rest = strip_verdict_feedback_args(args);
    Ok((
        VerdictArgs {
            session_id,
            outcome,
            steps,
            feedback,
            needs_reflection,
        },
        rest,
    ))
}

/// T53 reflection orchestration for one applied verdict:
/// mode-resolve (flag > env > config > harness), one reviewer
/// call, one summary line. Errors are reported, never fatal
/// (the verdict stands).
pub(crate) async fn run_verdict_reflection(
    memory: &primecortex_memory::MemoryStore,
    sessions: &primecortex_core::SessionStore,
    session_id: &str,
    verdict: &primecortex_core::SessionVerdict,
    flags: &crate::cli::Flags,
    dir: &std::path::Path,
) {
    let has_fb = verdict
        .feedback
        .as_deref()
        .is_some_and(|f| !f.trim().is_empty());
    let mode = {
        let mut probe = primecortex_core::AgentConfig::default();
        crate::cli::agent_build::apply_feedback_resolution_pub(&mut probe, flags, Some(dir));
        probe.feedback_reflection
    };
    if !mode.triggers_outcome(verdict.outcome, verdict.needs_reflection, has_fb) {
        return;
    }
    let reviewer = crate::cli::provider::pick_provider_for_review(flags);
    let cwd_now = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    match primecortex_core::apply_feedback_reflection(
        memory,
        sessions,
        session_id,
        verdict,
        &[],
        &cwd_now,
        mode,
        Some(reviewer),
        true,
    )
    .await
    {
        Ok(fr) if fr.ran => println!(
            "feedback reflection: items={} lesson={:?} facts={} tokens={:?}",
            fr.items_written,
            fr.lesson_id,
            fr.fact_ids.len(),
            fr.tokens
        ),
        Ok(_) => println!("feedback reflection: skipped"),
        Err(e) => eprintln!("feedback reflection failed (verdict stands): {e}"),
    }
}
