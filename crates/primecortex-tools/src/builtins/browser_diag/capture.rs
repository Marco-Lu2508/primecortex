//! Bounded stderr capture for Chromium children: a background
//! thread keeps only the last slice of output, so a flooding
//! browser can neither block on a full pipe nor grow memory.

use std::io::Read as _;
use std::process::Child;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Bytes of Chromium stderr retained (the last slice; older bytes
/// are discarded as new output arrives).
const STDERR_CAP_BYTES: usize = 8 * 1024;

/// Bounded capture of a Chromium child's stderr: a background
/// thread keeps only the last [`STDERR_CAP_BYTES`] bytes, so a
/// flooding browser can neither block on a full pipe nor grow
/// memory. Dropping the capture detaches the thread, which keeps
/// draining (to its bounded buffer) until the pipe closes; that
/// keeps long-lived sessions from ever blocking on stderr.
pub(crate) struct StderrCapture {
    buffer: Arc<Mutex<Vec<u8>>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StderrCapture {
    /// Take the child's piped stderr (if any) and start draining
    /// it on a background thread.
    pub(crate) fn attach(child: &mut Child) -> StderrCapture {
        let buffer = Arc::new(Mutex::new(Vec::new()));
        let handle = match child.stderr.take() {
            Some(mut reader) => {
                let buffer = Arc::clone(&buffer);
                Some(std::thread::spawn(move || {
                    let mut chunk = [0u8; 8192];
                    loop {
                        match reader.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let mut guard = buffer
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                guard.extend_from_slice(&chunk[..n]);
                                if guard.len() > STDERR_CAP_BYTES {
                                    let excess = guard.len() - STDERR_CAP_BYTES;
                                    guard.drain(..excess);
                                }
                            }
                        }
                    }
                }))
            }
            None => None,
        };
        StderrCapture { buffer, handle }
    }

    pub(super) fn snapshot(&self) -> String {
        let guard = self
            .buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        String::from_utf8_lossy(&guard).into_owned()
    }

    pub(super) async fn wait_drained(&self, grace: Duration) {
        let Some(handle) = &self.handle else {
            return;
        };
        let deadline = Instant::now() + grace;
        while !handle.is_finished() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Bytes currently retained (test observability for the cap).
    #[cfg(test)]
    pub(crate) fn buffered_len(&self) -> usize {
        self.buffer
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}
