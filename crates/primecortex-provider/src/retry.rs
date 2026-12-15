//! Retry policy with exponential backoff + jitter for transient failures.
//!
//! [`RetryConfig`] decides *whether* and *how long* to wait; the actual
//! sleeping goes through the [`Sleeper`] seam so tests can record delays
//! without real sleeps. Retryable means HTTP 429 / 5xx (see
//! [`is_retryable_status`]) or an explicit `Retry-After` hint; other 4xx
//! (401, 400, ...) fail immediately.

use primecortex_types::{PrimeCortexError, Result};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Backoff knobs for one provider operation.
#[derive(Debug, Clone, PartialEq)]
pub struct RetryConfig {
    /// Total attempts including the first try (`1` = never retry).
    pub max_attempts: u32,
    /// Delay before the first retry; doubles each attempt.
    pub base_delay: Duration,
    /// Upper bound for any single delay (before jitter).
    pub max_delay: Duration,
    /// Jitter fraction in `[0.0, 1.0]`: delay *= `1 ± fraction * rand`.
    pub jitter: f64,
    /// Timeout for receiving response headers on each attempt
    /// (`None` = no timeout). This is NOT a total-body timeout: once
    /// a streamed response starts, the per-chunk
    /// [`RetryConfig::idle_timeout`] governs instead, so a long
    /// generation that keeps producing bytes is never cut off by
    /// this value (D5).
    pub request_timeout: Option<Duration>,
    /// TCP/TLS connect timeout for [`super::http_client::http_client`].
    pub connect_timeout: Duration,
    /// Maximum gap between response body chunks before the stream
    /// fails with a timeout error (default 120 s, D5 item 2).
    pub idle_timeout: Duration,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            max_attempts: 4,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(10),
            jitter: 0.25,
            request_timeout: Some(Duration::from_secs(120)),
            connect_timeout: Duration::from_secs(10),
            idle_timeout: Duration::from_secs(120),
        }
    }
}

impl RetryConfig {
    /// Delay before attempt `attempt + 1` (0-based failed attempt), with
    /// full jitter from `rand01` in `[0.0, 1.0]`. Pure — unit-testable.
    #[must_use]
    pub fn delay_for(&self, attempt: u32, rand01: f64) -> Duration {
        let factor = 2u32.checked_pow(attempt).unwrap_or(u32::MAX) as f64;
        let raw = self.base_delay.as_secs_f64() * factor;
        let capped = raw.min(self.max_delay.as_secs_f64());
        let frac = self.jitter.clamp(0.0, 1.0);
        let jittered = capped * (1.0 + frac * (2.0 * rand01.clamp(0.0, 1.0) - 1.0));
        Duration::from_secs_f64(jittered.max(0.0))
    }

    /// Delay before attempt `attempt + 1`, honouring a server-sent
    /// `Retry-After` as a MINIMUM: the returned delay is
    /// `max(backoff, retry_after)` when a hint is present (D6),
    /// capped at [`super::wire_error::MAX_RETRY_AFTER`] so an absurd
    /// hint can never sleep unboundedly (PROV-7).
    #[must_use]
    pub fn delay_for_with_retry_after(
        &self,
        attempt: u32,
        rand01: f64,
        retry_after: Option<Duration>,
    ) -> Duration {
        let backoff = self.delay_for(attempt, rand01);
        retry_after.map_or(backoff, |hint| {
            backoff.max(hint.min(super::wire_error::MAX_RETRY_AFTER))
        })
    }

    /// Whether another attempt is allowed after `attempt` (0-based) failed.
    #[must_use]
    pub const fn allows_retry(&self, attempt: u32) -> bool {
        attempt + 1 < self.max_attempts
    }
}

/// Whether an HTTP status is worth retrying (429 rate-limit, 5xx server).
#[must_use]
pub fn is_retryable_status(status: u16) -> bool {
    status == 429 || (500..=599).contains(&status)
}

/// Whether a transport/stream error message indicates a transient disconnect
/// or truncated chunked/HTTP2 body (e.g. `error decoding response body`) that
/// is safe to retry.
#[must_use]
pub fn is_transient_stream_error_message(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("stream error")
        || m.contains("error decoding response body")
        || m.contains("connection reset")
        || m.contains("connection closed")
        || m.contains("unexpected eof")
        || m.contains("broken pipe")
        || m.contains("timed out")
        || m.contains("timeout")
        || m.contains("http2 error")
        || m.contains("incomplete message")
}

/// Whether a [`PrimeCortexError`] is transient enough to retry.
#[must_use]
pub fn is_retryable(err: &PrimeCortexError) -> bool {
    match err {
        PrimeCortexError::ProviderDetailed { status, message } => {
            *status == Some(429)
                || status.is_some_and(|s| (500..=599).contains(&s))
                || (status.is_none() && is_transient_stream_error_message(message))
        }
        PrimeCortexError::Provider(msg) => {
            msg.contains("503")
                || msg.contains("502")
                || msg.contains("500")
                || msg.contains("429")
                || is_transient_stream_error_message(msg)
        }
        _ => false,
    }
}

/// Sleep seam: production uses [`TokioSleeper`], tests record delays.
#[async_trait::async_trait]
pub trait Sleeper: Send + Sync {
    /// Sleep for `dur` (or record it, in tests).
    async fn sleep(&self, dur: Duration);
}

/// Real sleeper backed by `tokio::time::sleep`.
#[derive(Debug, Default, Clone, Copy)]
pub struct TokioSleeper;

#[async_trait::async_trait]
impl Sleeper for TokioSleeper {
    async fn sleep(&self, dur: Duration) {
        tokio::time::sleep(dur).await;
    }
}

/// Randomness seam for jitter (`[0.0, 1.0]`); tests inject constants.
pub trait JitterSource: Send + Sync {
    /// Next sample in `[0.0, 1.0]`.
    fn next01(&self) -> f64;
}

/// Wall-clock jitter from the system-nanosecond clock (no extra dep).
#[derive(Debug, Default, Clone, Copy)]
pub struct ClockJitter;

impl JitterSource for ClockJitter {
    fn next01(&self) -> f64 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        // xorshift-style mix of the low bits; only used for jitter spread.
        let mut x = (nanos as u64) ^ ((nanos >> 32) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        (x % 10_000) as f64 / 10_000.0
    }
}

/// Run `op` under `cfg`, retrying retryable failures with backoff.
/// `op` receives the 0-based attempt index and must be able to run again.
pub async fn retry<T, F, Fut>(
    cfg: &RetryConfig,
    sleeper: &Arc<dyn Sleeper>,
    jitter: &Arc<dyn JitterSource>,
    mut op: F,
) -> Result<T>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let mut attempt: u32 = 0;
    loop {
        match op(attempt).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !is_retryable(&e) || !cfg.allows_retry(attempt) {
                    return Err(e);
                }
                let delay = cfg.delay_for(attempt, jitter.next01());
                sleeper.sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct RecordingSleeper(Mutex<Vec<Duration>>);

    #[async_trait::async_trait]
    impl Sleeper for RecordingSleeper {
        async fn sleep(&self, dur: Duration) {
            self.0.lock().expect("lock").push(dur);
        }
    }

    struct FixedJitter(f64);
    impl JitterSource for FixedJitter {
        fn next01(&self) -> f64 {
            self.0
        }
    }

    fn cfg() -> RetryConfig {
        RetryConfig {
            max_attempts: 4,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(10),
            jitter: 0.25,
            request_timeout: None,
            ..RetryConfig::default()
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let c = cfg();
        // rand01 = 0.5 -> multiplier exactly 1.0
        assert_eq!(c.delay_for(0, 0.5), Duration::from_millis(200));
        assert_eq!(c.delay_for(1, 0.5), Duration::from_millis(400));
        assert_eq!(c.delay_for(2, 0.5), Duration::from_millis(800));
        assert_eq!(
            c.delay_for(10, 0.5),
            Duration::from_millis(10_000),
            "capped at max_delay"
        );
    }

    #[test]
    fn jitter_stays_within_band() {
        let c = cfg();
        let lo = c.delay_for(0, 0.0); // 1 - 0.25
        let hi = c.delay_for(0, 1.0); // 1 + 0.25
        assert_eq!(lo, Duration::from_millis(150));
        assert_eq!(hi, Duration::from_millis(250));
    }

    #[test]
    fn retryable_statuses() {
        assert!(is_retryable_status(429));
        assert!(is_retryable_status(500));
        assert!(is_retryable_status(503));
        assert!(!is_retryable_status(400));
        assert!(!is_retryable_status(401));
        assert!(!is_retryable_status(200));
    }

    #[test]
    fn retryable_errors() {
        assert!(is_retryable(&PrimeCortexError::ProviderDetailed {
            status: Some(429),
            message: "rate limited".into(),
        }));
        assert!(is_retryable(&PrimeCortexError::ProviderDetailed {
            status: Some(503),
            message: "unavailable".into(),
        }));
        assert!(!is_retryable(&PrimeCortexError::ProviderDetailed {
            status: Some(401),
            message: "unauthorized".into(),
        }));
        assert!(!is_retryable(&PrimeCortexError::InvalidInput("x".into())));
        assert!(is_retryable(&PrimeCortexError::ProviderDetailed {
            status: None,
            message: "stream error: error decoding response body".into(),
        }));
        assert!(is_retryable(&PrimeCortexError::Provider(
            "stream error: connection reset by peer".into()
        )));
    }

    #[test]
    fn allows_retry_respects_max_attempts() {
        let c = cfg();
        assert!(c.allows_retry(0));
        assert!(c.allows_retry(2));
        assert!(!c.allows_retry(3)); // 4th attempt was the last
    }

    #[tokio::test]
    async fn retries_then_succeeds_without_real_sleep() {
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let calls = Arc::new(Mutex::new(0u32));
        let calls2 = Arc::clone(&calls);
        let out: Result<&str> = retry(
            &cfg(),
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| {
                let calls = Arc::clone(&calls2);
                async move {
                    let mut n = calls.lock().expect("lock");
                    *n += 1;
                    if *n < 3 {
                        Err(PrimeCortexError::ProviderDetailed {
                            status: Some(429),
                            message: "rate limited".into(),
                        })
                    } else {
                        Ok("done")
                    }
                }
            },
        )
        .await;
        assert_eq!(out.expect("ok"), "done");
        assert_eq!(*calls.lock().expect("lock"), 3);
        let sleeps = sleeper.0.lock().expect("lock").clone();
        assert_eq!(
            sleeps,
            vec![Duration::from_millis(200), Duration::from_millis(400)]
        );
    }

    #[tokio::test]
    async fn non_retryable_fails_immediately() {
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let calls = Arc::new(Mutex::new(0u32));
        let calls2 = Arc::clone(&calls);
        let out: Result<&str> = retry(
            &cfg(),
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| {
                let calls = Arc::clone(&calls2);
                async move {
                    *calls.lock().expect("lock") += 1;
                    Err(PrimeCortexError::InvalidInput("bad".into()))
                }
            },
        )
        .await;
        assert!(out.is_err());
        assert_eq!(*calls.lock().expect("lock"), 1);
        assert!(sleeper.0.lock().expect("lock").is_empty());
    }

    #[tokio::test]
    async fn exhausts_attempts_and_returns_last_error() {
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let calls = Arc::new(Mutex::new(0u32));
        let calls2 = Arc::clone(&calls);
        let mut c = cfg();
        c.max_attempts = 3;
        let out: Result<()> = retry(
            &c,
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| {
                let calls = Arc::clone(&calls2);
                async move {
                    *calls.lock().expect("lock") += 1;
                    Err(PrimeCortexError::ProviderDetailed {
                        status: Some(503),
                        message: "down".into(),
                    })
                }
            },
        )
        .await;
        assert!(matches!(
            out,
            Err(PrimeCortexError::ProviderDetailed {
                status: Some(503),
                ..
            })
        ));
        assert_eq!(*calls.lock().expect("lock"), 3);
        assert_eq!(sleeper.0.lock().expect("lock").len(), 2);
    }
}
