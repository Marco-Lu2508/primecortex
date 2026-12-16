//! Classification of Chromium stderr into actionable hints, plus
//! the exit/timeout error shaping used by the launch waits.

use crate::builtins::browser_guard::strip_control_chars;
use primecortex_types::PrimeCortexError;
use std::time::Duration;

/// Characters of stderr tail included in an error message.
const STDERR_TAIL_CHARS: usize = 1024;
/// Characters of the single stderr line shown on the one-line
/// `doctor` browser summary.
const DOCTOR_LINE_MAX_CHARS: usize = 240;
/// Hint for Chromium's `No usable sandbox` fatal (containers whose
/// seccomp/user-namespace setup blocks Chromium's own sandbox).
const SANDBOX_HINT: &str = "Chromium has no usable sandbox in this environment (typical in \
containers without unprivileged user namespaces). Fix: enable user namespaces, or run the \
browser as root inside the container, or set PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when \
the container/VM itself is your isolation boundary.";
/// Hint when Chromium cannot reach an X display.
const DISPLAY_HINT: &str = "Chromium could not open a display (missing X server / cannot \
open display). Fix: run it headless, set DISPLAY to a running X server, or start Xvfb and \
set DISPLAY (for example DISPLAY=:99) before launching.";
/// Fallback hint when no known failure signature matches.
const GENERIC_HINT: &str = "no specific cause was recognised in Chromium's stderr; check \
the tail below and verify the binary runs standalone (for example `<binary> --version`).";

/// The last [`STDERR_TAIL_CHARS`] characters of `stderr` with
/// control characters stripped (newlines/tabs kept for readability).
#[must_use]
pub(crate) fn chromium_stderr_tail(stderr: &str) -> String {
    let stripped = strip_control_chars(stderr);
    let count = stripped.chars().count();
    if count > STDERR_TAIL_CHARS {
        stripped.chars().skip(count - STDERR_TAIL_CHARS).collect()
    } else {
        stripped
    }
}

/// Extract the library name from a loader line such as
/// `error while loading shared libraries: libnss3.so: cannot open
/// shared object file: ...`.
fn shared_library_name(stderr_lower: &str) -> Option<String> {
    let idx = stderr_lower.find("error while loading shared libraries")?;
    // SAFETY-UTF8: `idx + marker.len()` crosses the ASCII marker found
    // by `find` on the same string.
    #[allow(clippy::string_slice)]
    let rest = &stderr_lower[idx + "error while loading shared libraries".len()..];
    let rest = rest.trim_start_matches([':', ' ']);
    let name: String = rest
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != ':')
        .collect();
    // Only accept tokens that look like a shared-library file name;
    // a colon followed by prose (`: cannot open ...`) names nothing.
    if name.contains(".so") {
        Some(name)
    } else {
        None
    }
}

/// Classify Chromium stderr into an actionable hint. Matching is
/// case-insensitive over the bounded capture.
#[must_use]
pub(crate) fn classify_chromium_stderr(stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("no usable sandbox") {
        SANDBOX_HINT.to_owned()
    } else if lower.contains("error while loading shared libraries") {
        match shared_library_name(&lower) {
            Some(lib) => format!(
                "Chromium is missing a system library ({lib}); install the package that \
                 provides {lib} (for example your distro's Chromium library dependencies), \
                 then retry."
            ),
            None => "Chromium is missing a required shared library; install your distro's \
                     Chromium library dependencies, then retry."
                .to_owned(),
        }
    } else if lower.contains("missing x server") || lower.contains("cannot open display") {
        DISPLAY_HINT.to_owned()
    } else {
        GENERIC_HINT.to_owned()
    }
}

fn format_budget(budget: Duration) -> String {
    if budget >= Duration::from_secs(1) {
        format!("{} s", budget.as_secs())
    } else {
        format!("{} ms", budget.as_millis())
    }
}

/// Whether `line` is a Chromium backtrace frame (`#6 0x… chrome+0x…`):
/// such lines are noise on a one-line summary and never selected.
fn is_backtrace_frame(line: &str) -> bool {
    line.trim_start()
        .strip_prefix('#')
        .is_some_and(|rest| rest.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

fn truncate_doctor_line(line: &str) -> String {
    if line.chars().count() > DOCTOR_LINE_MAX_CHARS {
        let head: String = line.chars().take(DOCTOR_LINE_MAX_CHARS).collect();
        format!("{head}…")
    } else {
        line.to_owned()
    }
}

/// The single most relevant line of Chromium `stderr` for the
/// one-line `doctor` browser summary: the first line containing
/// `FATAL` or `ERROR` (case-insensitive), otherwise the last
/// non-empty line. Backtrace frames (`#6 0x…`) are never selected,
/// control characters are stripped, and the result is capped at
/// [`DOCTOR_LINE_MAX_CHARS`] chars. `None` when no usable line
/// exists. Tool errors keep the full bounded tail; this is only
/// for the short doctor line.
#[must_use]
pub(crate) fn most_relevant_stderr_line(stderr: &str) -> Option<String> {
    let stripped = strip_control_chars(stderr);
    let first_hit = stripped.lines().find_map(|line| {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if !trimmed.is_empty()
            && !is_backtrace_frame(trimmed)
            && (lower.contains("fatal") || lower.contains("error"))
        {
            Some(trimmed)
        } else {
            None
        }
    });
    let picked = match first_hit {
        Some(line) => Some(line),
        None => stripped
            .lines()
            .rev()
            .map(str::trim)
            .find(|trimmed| !trimmed.is_empty() && !is_backtrace_frame(trimmed)),
    };
    picked.map(truncate_doctor_line)
}

fn tail_or_none(stderr: &str) -> String {
    let tail = chromium_stderr_tail(stderr.trim());
    if tail.is_empty() {
        "(no stderr captured)".to_owned()
    } else {
        tail
    }
}

/// Error for a Chromium that exited before its endpoint answered:
/// exit status, classified hint, and bounded stderr tail.
pub(super) fn exited_error(
    context: &str,
    port: u16,
    status: &str,
    stderr: &str,
) -> PrimeCortexError {
    PrimeCortexError::Tool(format!(
        "{context}: Chromium exited ({status}) before its debugging endpoint answered \
         on 127.0.0.1:{port}. Hint: {} Stderr tail: {}",
        classify_chromium_stderr(stderr),
        tail_or_none(stderr),
    ))
}

/// Error for a Chromium still running when the budget expired
/// without the endpoint ever answering.
pub(super) fn silent_error(
    context: &str,
    port: u16,
    budget: Duration,
    stderr: &str,
) -> PrimeCortexError {
    PrimeCortexError::Tool(format!(
        "{context}: Chromium still running, endpoint silent after {} \
         (127.0.0.1:{port} never answered). Hint: {} Stderr tail: {}",
        format_budget(budget),
        classify_chromium_stderr(stderr),
        tail_or_none(stderr),
    ))
}

#[cfg(test)]
mod tests {
    use super::{chromium_stderr_tail, classify_chromium_stderr, most_relevant_stderr_line};

    #[test]
    fn classify_names_the_sandbox_hint_verbatim() {
        let hint = classify_chromium_stderr(
            "FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] \
             No usable sandbox! Update your kernel",
        );
        assert_eq!(
            hint,
            "Chromium has no usable sandbox in this environment (typical in containers \
             without unprivileged user namespaces). Fix: enable user namespaces, or run the \
             browser as root inside the container, or set \
             PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when the container/VM itself is your \
             isolation boundary."
        );
    }

    #[test]
    fn classify_names_the_missing_shared_library() {
        let hint = classify_chromium_stderr(
            "fakechromium: error while loading shared libraries: libfakelib.so.7: \
             cannot open shared object file: No such file or directory",
        );
        assert!(
            hint.contains("missing a system library (libfakelib.so.7)"),
            "hint must name the library: {hint}"
        );
        let unnamed = classify_chromium_stderr(
            "error while loading shared libraries:  cannot open shared object file",
        );
        assert!(
            unnamed.contains("missing a required shared library"),
            "unnamed library still gets the generic library hint: {unnamed}"
        );
    }

    #[test]
    fn classify_covers_display_and_generic_cases() {
        for stderr in [
            "[ERROR] Missing X server or $DISPLAY",
            "Gtk-WARNING **: cannot open display: :99",
        ] {
            let hint = classify_chromium_stderr(stderr);
            assert!(
                hint.contains("could not open a display") && hint.contains("Xvfb"),
                "{stderr:?} -> {hint}"
            );
        }
        let generic = classify_chromium_stderr("some other chromium complaint");
        assert!(
            generic.contains("no specific cause was recognised"),
            "unknown stderr stays generic: {generic}"
        );
    }

    #[test]
    fn stderr_tail_strips_controls_and_caps_at_1kib_chars() {
        let mut raw = String::from("\u{1b}[31mred\u{7} ");
        raw.push_str(&"x".repeat(5000));
        raw.push_str("\u{1b}[0mend");
        let tail = chromium_stderr_tail(&raw);
        assert!(
            tail.chars().count() <= 1024,
            "tail capped: {}",
            tail.chars().count()
        );
        assert!(!tail.contains('\u{1b}'));
        assert!(!tail.contains('\u{7}'));
        assert!(tail.ends_with("end"), "tail keeps the end: {tail:?}");
        assert_eq!(chromium_stderr_tail("clean\ntext\t"), "clean\ntext\t");
    }

    #[test]
    fn relevant_line_prefers_first_fatal_or_error_and_skips_frames() {
        let stderr = "startup noise\n\
            FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] No usable sandbox! Update your kernel\n\
            #6 0x00007f00deadbeef chrome+0x1234\n\
            #7 0x00007f00deadbeef chrome+0x5678\n";
        assert_eq!(
            most_relevant_stderr_line(stderr).as_deref(),
            Some(
                "FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] \
                 No usable sandbox! Update your kernel"
            )
        );
        // Case-insensitive `error` counts; the first hit wins.
        let stderr = "first line\n[error] boom happened\nFATAL: later\n";
        assert_eq!(
            most_relevant_stderr_line(stderr).as_deref(),
            Some("[error] boom happened")
        );
    }

    #[test]
    fn relevant_line_falls_back_to_last_non_empty_non_frame() {
        let stderr = "first line\nsecond line\n\n#6 0x00007f00deadbeef chrome+0x1234\n";
        assert_eq!(
            most_relevant_stderr_line(stderr).as_deref(),
            Some("second line")
        );
        assert_eq!(most_relevant_stderr_line(""), None);
        assert_eq!(most_relevant_stderr_line("  \n\n"), None);
        assert_eq!(
            most_relevant_stderr_line("#6 0x00007f00deadbeef chrome+0x1234\n"),
            None
        );
        let long = format!("FATAL {}\n", "x".repeat(500));
        let picked = most_relevant_stderr_line(&long).expect("long line picked");
        assert!(
            picked.chars().count() <= 241,
            "doctor line capped: {} chars",
            picked.chars().count()
        );
    }
}
