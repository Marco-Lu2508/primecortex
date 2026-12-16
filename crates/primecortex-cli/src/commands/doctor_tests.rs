//! Unit tests for the one-line `doctor` browser summary.
use super::{DoctorProblems, browser_doctor_line};
use primecortex_tools::ChromiumDoctorReport;
use std::time::Duration;

const FATAL_LINE: &str = "FATAL:content/browser/zygote_host/zygote_host_impl_linux.cc:144] \
    No usable sandbox! Update your kernel";
const SANDBOX_HINT: &str = "Chromium has no usable sandbox in this environment (typical in \
    containers without unprivileged user namespaces). Fix: enable user namespaces, or run the \
    browser as root inside the container, or set PRIMECORTEX_CHROMIUM_NO_SANDBOX=1 only when \
    the container/VM itself is your isolation boundary.";

/// Sandbox-fatal report (as produced for a fake chromium whose
/// stderr ends in backtrace frames): the doctor line is status +
/// hint + the FATAL line — one line, no frames, no tail.
#[test]
fn doctor_line_is_status_hint_and_single_stderr_line() {
    let report = ChromiumDoctorReport {
        binary: Some("/fake/chromium".to_owned()),
        elapsed: None,
        problem: Some(format!(
            "doctor: Chromium exited (signal: 6 (SIGABRT)) before its debugging endpoint \
             answered on 127.0.0.1:9222. Hint: {SANDBOX_HINT} Stderr tail: {FATAL_LINE}\n\
             #6 0x00007f00deadbeef chrome+0x1234\n#7 0x00007f00deadbeef chrome+0x5678"
        )),
        hint: Some(SANDBOX_HINT.to_owned()),
        stderr_line: Some(FATAL_LINE.to_owned()),
    };
    let line = browser_doctor_line(&report);
    eprintln!("DOCTOR-LINE-EXAMPLE {line}");
    assert!(!line.contains('\n'), "single line: {line:?}");
    assert!(
        line.contains("/fake/chromium — failed:"),
        "binary + status: {line}"
    );
    assert!(line.contains(SANDBOX_HINT), "classified hint: {line}");
    assert!(line.contains(FATAL_LINE), "relevant stderr line: {line}");
    assert!(
        !line.contains("#6") && !line.contains("chrome+0x"),
        "no backtrace frames: {line}"
    );
    assert!(
        !line.contains("Stderr tail:"),
        "no multi-line tail dump: {line}"
    );
}

#[test]
fn doctor_line_ok_and_fallback_shapes() {
    let ok = ChromiumDoctorReport {
        binary: Some("/usr/bin/chromium".to_owned()),
        elapsed: Some(Duration::from_millis(12)),
        problem: None,
        hint: None,
        stderr_line: None,
    };
    assert_eq!(
        browser_doctor_line(&ok),
        "  browser:   /usr/bin/chromium — ok (12 ms)"
    );

    // No relevant stderr line (e.g. endpoint silent): fall back to
    // the full problem text, which carries status + budget.
    let silent = ChromiumDoctorReport {
        binary: Some("/fake/chromium".to_owned()),
        elapsed: None,
        problem: Some("doctor: Chromium still running, endpoint silent after 10 s".to_owned()),
        hint: None,
        stderr_line: None,
    };
    let line = browser_doctor_line(&silent);
    assert!(
        line.contains("endpoint silent after 10 s"),
        "fallback keeps problem: {line}"
    );

    let missing = ChromiumDoctorReport {
        binary: None,
        elapsed: None,
        problem: Some("not found — set PRIMECORTEX_CHROMIUM=/path/to/chromium".to_owned()),
        hint: None,
        stderr_line: None,
    };
    assert!(browser_doctor_line(&missing).contains("not found"));
}

/// CLI-7: every failure verdict class flips `has_problems` (the
/// exit-1 trigger in `cmd_doctor`); the clean default does not.
#[test]
fn doctor_problems_any_verdict_flips_has_problems() {
    assert!(!DoctorProblems::default().has_problems());
    for mark in [
        (|p: &mut DoctorProblems| p.config = true) as fn(&mut DoctorProblems),
        (|p| p.route = true),
        (|p| p.data_dir = true),
        (|p| p.browser = true),
        (|p| p.probe = true),
    ] {
        let mut problems = DoctorProblems::default();
        mark(&mut problems);
        assert!(problems.has_problems());
    }
}
