// T29 lint policy: test-support module shared by integration tests.
#![allow(clippy::unwrap_used, clippy::expect_used)]
//! Shared test support for integration tests that spawn the real
//! binary as a long-running child process.
//!
//! The failure mode this exists for: a test that reads the child's
//! stdout with a blocking `read_line` never re-checks its deadline
//! while the child stays silent, so one hung child hangs the whole
//! test binary (observed in CI: 70+ minutes). Here stdout is read on
//! its own thread and forwarded over an `mpsc` channel so the test
//! thread waits with `recv_timeout`; stderr is drained on a second
//! thread into a shared buffer so a full pipe can never block the
//! child; and [`GuardedChild`]'s `Drop` kills and reaps the child on
//! every exit path, panic included, so no child outlives its test.
//!
//! [`GuardedChild`]: GuardedChild

use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Command, ExitStatus, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Stdout lines retained for diagnostics/output assembly (oldest dropped).
const MAX_RETAINED_STDOUT_LINES: usize = 2000;
/// Stderr retained for diagnostics: trim to the last 64 KiB past 128 KiB.
const STDERR_TRIM_AT: usize = 128 * 1024;
const STDERR_TRIM_TO: usize = 64 * 1024;
/// Poll interval for `try_wait` loops.
const POLL: Duration = Duration::from_millis(10);

/// Upper bound for "the spawned binary answers / exits" waits in e2e
/// tests. Waits return as soon as the condition holds, so a generous
/// bound costs nothing on a healthy run; 10-15 s bounds failed on a
/// loaded host (load avg > 15: ACP initialize answered after >15 s).
#[allow(dead_code)]
pub const PROC_DEADLINE: Duration = Duration::from_secs(60);

/// A spawned child whose pipes are drained by background threads and
/// which is killed + reaped on drop if still running.
pub struct GuardedChild {
    child: Option<Child>,
    stdout_rx: mpsc::Receiver<String>,
    stdout_lines: Arc<Mutex<Vec<String>>>,
    stdout_done: Arc<AtomicBool>,
    stdout_thread: Option<std::thread::JoinHandle<()>>,
    stderr_buf: Arc<Mutex<String>>,
    stderr_done: Arc<AtomicBool>,
    stderr_thread: Option<std::thread::JoinHandle<()>>,
}

impl GuardedChild {
    /// Spawn `cmd` (stdout/stderr must be configured piped) and start
    /// the drain threads. Stdin stays with the child; take it via
    /// [`GuardedChild::take_stdin`] or close it via
    /// [`GuardedChild::close_stdin`].
    pub fn spawn(cmd: &mut Command) -> Self {
        let mut child = cmd.spawn().expect("spawn guarded child");
        let stdout_pipe = child
            .stdout
            .take()
            .expect("guarded child stdout must be piped");
        let stderr_pipe = child
            .stderr
            .take()
            .expect("guarded child stderr must be piped");

        let (tx, rx) = mpsc::channel::<String>();
        let stdout_lines = Arc::new(Mutex::new(Vec::new()));
        let stdout_done = Arc::new(AtomicBool::new(false));
        let stdout_thread = {
            let shared = Arc::clone(&stdout_lines);
            let done = Arc::clone(&stdout_done);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stdout_pipe);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let mut kept = shared.lock().unwrap_or_else(|e| e.into_inner());
                            kept.push(line.clone());
                            if kept.len() > MAX_RETAINED_STDOUT_LINES {
                                let drop_n = kept.len() - MAX_RETAINED_STDOUT_LINES;
                                kept.drain(..drop_n);
                            }
                            drop(kept);
                            if tx.send(line.clone()).is_err() {
                                break;
                            }
                        }
                    }
                }
                done.store(true, Ordering::SeqCst);
            })
        };

        let stderr_buf = Arc::new(Mutex::new(String::new()));
        let stderr_done = Arc::new(AtomicBool::new(false));
        let stderr_thread = {
            let shared = Arc::clone(&stderr_buf);
            let done = Arc::clone(&stderr_done);
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stderr_pipe);
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let mut kept = shared.lock().unwrap_or_else(|e| e.into_inner());
                            kept.push_str(&line);
                            if kept.len() > STDERR_TRIM_AT {
                                let excess = kept.len() - STDERR_TRIM_TO;
                                kept.drain(..excess);
                            }
                        }
                    }
                }
                done.store(true, Ordering::SeqCst);
            })
        };

        Self {
            child: Some(child),
            stdout_rx: rx,
            stdout_lines,
            stdout_done,
            stdout_thread: Some(stdout_thread),
            stderr_buf,
            stderr_done,
            stderr_thread: Some(stderr_thread),
        }
    }

    /// Take the child's stdin handle (write prompts, then drop it to
    /// signal EOF).
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    /// Close the child's stdin (EOF), matching `Command::output`.
    pub fn close_stdin(&mut self) {
        drop(self.take_stdin());
    }
    /// Wait (at most `timeout`) for a stdout line satisfying `pred`.
    /// Returns the matched line without its trailing newline, or
    /// `None` on timeout/EOF. Never blocks past the deadline: the
    /// read itself happens on the drain thread.
    pub fn wait_for_line(&self, pred: impl Fn(&str) -> bool, timeout: Duration) -> Option<String> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            match self.stdout_rx.recv_timeout(remaining) {
                Ok(line) => {
                    if pred(&line) {
                        return Some(line.trim_end().to_owned());
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                    return None;
                }
            }
        }
    }

    /// Non-blocking poll: `Some(status)` once the child has exited.
    #[must_use]
    pub fn try_wait(&mut self) -> Option<ExitStatus> {
        self.child
            .as_mut()
            .and_then(|c| c.try_wait().expect("try_wait guarded child"))
    }

    /// Poll for exit up to `timeout`; on expiry kill + reap and
    /// return `None`.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Option<ExitStatus> {
        match self.poll_wait(timeout) {
            Some(status) => Some(status),
            None => {
                self.kill_and_reap();
                None
            }
        }
    }

    /// Close stdin, then wait up to `timeout` for exit and collect
    /// the drained stdout/stderr into an [`Output`]. On timeout the
    /// child is killed + reaped and this panics with the last lines
    /// of both streams (a test failure, never a hang).
    pub fn wait_output_timeout(&mut self, timeout: Duration) -> Output {
        self.close_stdin();
        match self.poll_wait(timeout) {
            Some(status) => self.assemble(status),
            None => {
                let diagnostics = self.diagnostics();
                self.kill_and_reap();
                panic!("child did not exit within {timeout:?}; last lines:\n{diagnostics}");
            }
        }
    }

    /// Like [`GuardedChild::wait_output_timeout`] but returns `None`
    /// on timeout instead of panicking (for use in `Drop` guards).
    pub fn try_wait_output_timeout(&mut self, timeout: Duration) -> Option<Output> {
        self.close_stdin();
        self.poll_wait(timeout)
            .map(|status| self.assemble(status))
            .or_else(|| {
                self.kill_and_reap();
                None
            })
    }

    /// Send SIGINT to the child (Unix). Returns whether the signal
    /// was delivered; always `false` on non-Unix.
    pub fn signal_int(&self) -> bool {
        #[cfg(unix)]
        {
            self.child
                .as_ref()
                .is_some_and(|c| unsafe { libc_kill(c.id() as i32, 2) == 0 })
        }
        #[cfg(not(unix))]
        {
            false
        }
    }

    /// SIGINT the child (Unix; kill fallback elsewhere), then wait
    /// at most `timeout` for exit; on expiry kill + reap.
    // Retained test helper: the ticker e2e now polls with
    // `signal_int` + `try_wait` (retryable), but other tests may
    // prefer this one-shot form.
    #[allow(dead_code)]
    pub fn wait_after_int(&mut self, timeout: Duration) -> Option<ExitStatus> {
        if !self.signal_int() {
            self.kill_now();
        }
        self.wait_timeout(timeout)
    }

    /// Kill the child (SIGKILL / TerminateProcess), without waiting.
    #[allow(dead_code)]
    pub fn kill_now(&mut self) {
        if let Some(child) = self.child.as_mut() {
            let _ = child.kill();
        }
    }

    /// Last 40 lines of stdout and stderr, for failure messages.
    #[must_use]
    pub fn diagnostics(&self) -> String {
        let out = self.stdout_lines.lock().unwrap_or_else(|e| e.into_inner());
        let out_tail: Vec<&str> = out
            .iter()
            .rev()
            .take(40)
            .map(|l| l.trim_end())
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let err = self.stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
        let err_lines: Vec<&str> = err.lines().collect();
        let err_tail = &err_lines[err_lines.len().saturating_sub(40)..];
        format!(
            "--- stdout (last {} of {} lines) ---\n{}\n--- stderr (last {} of {} lines) ---\n{}",
            out_tail.len(),
            out.len(),
            out_tail.join("\n"),
            err_tail.len(),
            err_lines.len(),
            err_tail.join("\n")
        )
    }

    fn poll_wait(&mut self, timeout: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait() {
                self.child.take();
                self.finish_readers(Duration::from_secs(2));
                return Some(status);
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(POLL);
        }
    }

    fn kill_and_reap(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        let _ = child.kill();
        wait_reaped(&mut child, Duration::from_secs(5));
    }

    fn assemble(&mut self, status: ExitStatus) -> Output {
        let stdout: Vec<u8> = self
            .stdout_lines
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .flat_map(|l| l.as_bytes().to_owned())
            .collect();
        let stderr: Vec<u8> = self
            .stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_bytes()
            .to_owned();
        Output {
            status,
            stdout,
            stderr,
        }
    }

    /// Join the drain threads once both signal EOF (bounded); leave
    /// them detached if a grandchild still holds a pipe open.
    fn finish_readers(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while !(self.stdout_done.load(Ordering::SeqCst) && self.stderr_done.load(Ordering::SeqCst))
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        if self.stdout_done.load(Ordering::SeqCst)
            && let Some(handle) = self.stdout_thread.take()
        {
            let _ = handle.join();
        }
        if self.stderr_done.load(Ordering::SeqCst)
            && let Some(handle) = self.stderr_thread.take()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for GuardedChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let running = matches!(child.try_wait(), Ok(None));
            if running {
                let _ = child.kill();
                wait_reaped(&mut child, Duration::from_secs(5));
            }
            // Drain threads are detached by dropping their handles;
            // they end at pipe EOF (now that the child is reaped) or
            // when the stdout receiver above is dropped with `self`.
        }
    }
}

/// Reap `child` within `timeout` (`wait` only as a last resort after
/// a kill that should have landed).
fn wait_reaped(child: &mut Child, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.wait();
                    return;
                }
                std::thread::sleep(POLL);
            }
            Err(_) => return,
        }
    }
}

/// Spawn `cmd`, close its stdin, and collect output with a timeout
/// (panics with diagnostics on expiry). The replacement for a bare
/// blocking `Command::output` in tests.
pub fn output_timed(cmd: &mut Command, timeout: Duration) -> Output {
    GuardedChild::spawn(cmd).wait_output_timeout(timeout)
}

/// Non-panicking [`output_timed`] (for `Drop` guards).
pub fn try_output_timed(cmd: &mut Command, timeout: Duration) -> Option<Output> {
    GuardedChild::spawn(cmd).try_wait_output_timeout(timeout)
}

/// Whether `pid` currently names a live process (Unix `kill(pid, 0)`;
/// EPERM also proves existence). Always `false` on non-Unix.
#[must_use]
pub fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if unsafe { libc_kill(pid as i32, 0) } == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(1)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Signal exactly `pid` (the pid a test itself started/recorded).
/// Returns whether the signal was delivered; `false` on non-Unix.
pub fn signal_pid(pid: u32, sig: i32) -> bool {
    #[cfg(unix)]
    {
        unsafe { libc_kill(pid as i32, sig) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = (pid, sig);
        false
    }
}

/// Minimal `kill(2)` binding (no libc dependency in test code).
#[cfg(unix)]
unsafe fn libc_kill(pid: i32, sig: i32) -> i32 {
    unsafe extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    unsafe { kill(pid, sig) }
}
