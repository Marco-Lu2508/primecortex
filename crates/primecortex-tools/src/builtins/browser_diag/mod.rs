//! Chromium launch diagnostics: bounded stderr capture, fast
//! failure when the browser exits before its DevTools endpoint
//! answers, and classified actionable hints.
//!
//! Every Chromium launch site (the `browser.*` sessions, the
//! one-shot `browser.fetch` render, and the `doctor` probe) spawns
//! Chromium with stderr piped into a [`StderrCapture`] and waits
//! via [`discover_page_diag`] / `wait_for_version_diag` instead
//! of discarding stderr and burning the full timeout budget. A
//! Chromium that exits early (the classic container failure: no
//! usable sandbox) now fails in well under 2 s with the exit
//! status, a classified hint, and the tail of its own stderr.
//! `--no-sandbox` is never added automatically; the sandbox hint
//! only explains the operator opt-in.

mod capture;
mod classify;
mod pipe_probe;
mod poll;
mod probe;

pub(crate) use capture::StderrCapture;
pub(crate) use poll::discover_page_diag;
pub use probe::{ChromiumDoctorReport, chromium_doctor_report};

#[cfg(test)]
mod doctor_tests;
#[cfg(test)]
mod tests;
