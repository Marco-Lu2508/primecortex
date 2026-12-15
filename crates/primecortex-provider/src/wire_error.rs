//! Internal HTTP error type carrying `Retry-After` (D6).
//!
//! `PrimeCortexError` has no field for a retry hint, so wires
//! surface status failures as [`ProviderHttpError`] while the
//! retry loop runs, honour [`RetryConfig::delay_for_with_retry_after`],
//! and only map to `PrimeCortexError` at the crate boundary via
//! [`ProviderHttpError::into_prime`].

use super::retry::{
    JitterSource, RetryConfig, Sleeper, is_retryable_status, is_transient_stream_error_message,
};
use primecortex_types::{PrimeCortexError, Result};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// One HTTP failure with its optional `Retry-After` hint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHttpError {
    /// HTTP status code, when the provider sent one.
    pub status: Option<u16>,
    /// Human-readable detail (body excerpt; never credentials).
    pub message: String,
    /// Parsed `Retry-After` delay, when the wire sent a usable one.
    pub retry_after: Option<Duration>,
}

impl ProviderHttpError {
    /// Build from a status + message without a retry hint.
    #[must_use]
    pub fn new(status: Option<u16>, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            retry_after: None,
        }
    }

    /// Attach a `Retry-After` hint (already parsed).
    #[must_use]
    pub fn with_retry_after(mut self, retry_after: Option<Duration>) -> Self {
        self.retry_after = retry_after;
        self
    }

    /// Map to the shared public error type at the crate boundary.
    #[must_use]
    pub fn into_prime(self) -> PrimeCortexError {
        PrimeCortexError::ProviderDetailed {
            status: self.status,
            message: self.message,
        }
    }

    /// Whether retrying/falling back on this failure is safe:
    /// 429/5xx, or a transient transport/timeout message with no
    /// status. Everything else (400/401/403/404, missing key,
    /// invalid input) is terminal (D7).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self.status {
            Some(status) => is_retryable_status(status),
            None => is_transient_stream_error_message(&self.message),
        }
    }
}

impl std::fmt::Display for ProviderHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.status {
            Some(status) => write!(f, "provider error (status {status}): {}", self.message),
            None => write!(f, "provider error: {}", self.message),
        }
    }
}

impl std::error::Error for ProviderHttpError {}

/// Map a non-2xx response to [`ProviderHttpError`], reading the
/// `Retry-After` header (seconds or HTTP-date) before the body is
/// consumed. `prefix` labels the wire in the message.
pub async fn status_error_internal(resp: reqwest::Response, prefix: &str) -> ProviderHttpError {
    let status = resp.status();
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_retry_after(value, unix_now_secs()));
    let bytes = crate::http_client::read_body_prefix(resp, 8 * 1024).await;
    let text = String::from_utf8_lossy(&bytes);
    ProviderHttpError {
        status: Some(status.as_u16()),
        message: format!(
            "{prefix} returned {status}: {}",
            text.chars().take(300).collect::<String>()
        ),
        retry_after,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Largest `Retry-After` hint honoured as a sleep (PROV-7): beyond
/// this the retry is refused terminally instead of hanging the
/// turn past any user cancel.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(300);

/// Parse a `Retry-After` header value: delta-seconds (`120`) or
/// an HTTP-date in IMF-fixdate form (`Wed, 21 Oct 2015 07:28:00
/// GMT`, the format servers must send; RFC 850 / asctime forms
/// are not accepted). Dates in the past clamp to zero. `now_secs`
/// is injected for testability.
#[must_use]
pub fn parse_retry_after(value: &str, now_secs: u64) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse::<u64>() {
        return Some(Duration::from_secs(secs));
    }
    let target = parse_http_date_secs(value)?;
    Some(Duration::from_secs(target.saturating_sub(now_secs)))
}

/// Parse `Wed, 21 Oct 2015 07:28:00 GMT` to unix seconds.
fn parse_http_date_secs(value: &str) -> Option<u64> {
    // `<wkday>, <day> <mon> <year> <hh>:<mm>:<ss> GMT`
    let (_, rest) = value.split_once(',')?;
    let mut parts = rest.split_whitespace();
    let day: u64 = parts.next()?.parse().ok()?;
    let month = month_number(parts.next()?)?;
    let year: i64 = parts.next()?.parse().ok()?;
    let time = parts.next()?;
    let mut hms = time.split(':');
    let hour: u64 = hms.next()?.parse().ok()?;
    let minute: u64 = hms.next()?.parse().ok()?;
    let second: u64 = hms.next()?.parse().ok()?;
    if hms.next().is_some() || parts.next().is_some_and(|zone| zone != "GMT") {
        return None;
    }
    // PROV-7: validate ranges — day 99 / hour 99 must not parse
    // into a far-future date the retry loop would sleep on.
    if !(1970..=9999).contains(&year) || hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let max_day = days_in_month(year, month)?;
    if day == 0 || day > max_day {
        return None;
    }
    let days = days_from_civil(year, month, day)?;
    days.checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)
}

fn month_number(name: &str) -> Option<u64> {
    match name {
        "Jan" => Some(1),
        "Feb" => Some(2),
        "Mar" => Some(3),
        "Apr" => Some(4),
        "May" => Some(5),
        "Jun" => Some(6),
        "Jul" => Some(7),
        "Aug" => Some(8),
        "Sep" => Some(9),
        "Oct" => Some(10),
        "Nov" => Some(11),
        "Dec" => Some(12),
        _ => None,
    }
}

/// Days in `month` (1-12) of `year` (proleptic Gregorian leap rule).
fn days_in_month(year: i64, month: u64) -> Option<u64> {
    let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => Some(31),
        4 | 6 | 9 | 11 => Some(30),
        2 => Some(if leap { 29 } else { 28 }),
        _ => None,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date
/// (Howard Hinnant's `days_from_civil`).
fn days_from_civil(year: i64, month: u64, day: u64) -> Option<u64> {
    let year_adj = if month <= 2 { year - 1 } else { year };
    let era = if year_adj >= 0 {
        year_adj / 400
    } else {
        (year_adj - 399) / 400
    };
    let yoe = year_adj - era * 400; // [0, 399]
    let mp = if month > 2 { month - 3 } else { month + 9 }; // Mar=0 .. Feb=11
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy as i64;
    let days = era * 146_097 + doe - 719_468;
    u64::try_from(days).ok()
}

/// Run `op` under `cfg`, retrying retryable [`ProviderHttpError`]s
/// and honouring `Retry-After` as a minimum delay. The final
/// error is mapped to [`PrimeCortexError`] here, at the boundary.
pub async fn retry_http<T, F, Fut>(
    cfg: &RetryConfig,
    sleeper: &Arc<dyn Sleeper>,
    jitter: &Arc<dyn JitterSource>,
    mut op: F,
) -> Result<T>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = std::result::Result<T, ProviderHttpError>>,
{
    let mut attempt: u32 = 0;
    loop {
        match op(attempt).await {
            Ok(v) => return Ok(v),
            Err(e) => {
                if !e.is_retryable() || !cfg.allows_retry(attempt) {
                    return Err(e.into_prime());
                }
                // PROV-7: an absurd Retry-After is terminal, not a
                // multi-hour sleep past any user cancel.
                if e.retry_after.is_some_and(|h| h > MAX_RETRY_AFTER) {
                    return Err(e.into_prime());
                }
                let hint = e.retry_after;
                let delay = cfg.delay_for_with_retry_after(attempt, jitter.next01(), hint);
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

    #[test]
    fn retry_after_seconds_and_http_date() {
        assert_eq!(
            parse_retry_after("120", 1_700_000_000),
            Some(Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("  3 ", 1_700_000_000),
            Some(Duration::from_secs(3))
        );
        // Wed, 21 Oct 2015 07:28:00 GMT == 1445412480.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", 1445412480 - 90),
            Some(Duration::from_secs(90))
        );
        // Past dates clamp to zero instead of going negative.
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", 1445412480 + 500),
            Some(Duration::from_secs(0))
        );
        assert_eq!(parse_retry_after("soon", 0), None);
        assert_eq!(parse_retry_after("-5", 0), None);
        // PROV-7 regression: out-of-range fields must not parse.
        assert_eq!(parse_retry_after("Wed, 99 Oct 2015 07:28:00 GMT", 0), None);
        assert_eq!(parse_retry_after("Wed, 21 Oct 2015 99:28:00 GMT", 0), None);
        assert_eq!(parse_retry_after("Wed, 31 Apr 2015 07:28:00 GMT", 0), None);
        assert_eq!(parse_retry_after("Wed, 21 Foo 2015 07:28:00 GMT", 0), None);
        // Feb 29 in a leap year is valid; in a common year it is not.
        assert!(parse_retry_after("Mon, 29 Feb 2016 07:28:00 GMT", 0).is_some());
        assert_eq!(parse_retry_after("Sun, 29 Feb 2015 07:28:00 GMT", 0), None);
    }

    #[tokio::test]
    async fn absurd_retry_after_is_terminal_not_a_sleep() {
        // PROV-7 regression.
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let cfg = RetryConfig::default();
        let out: Result<&str> = retry_http(
            &cfg,
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| async move {
                Err(ProviderHttpError {
                    status: Some(429),
                    message: "rate limited".into(),
                    retry_after: Some(Duration::from_secs(9_999_999)),
                })
            },
        )
        .await;
        assert!(matches!(
            out,
            Err(PrimeCortexError::ProviderDetailed {
                status: Some(429),
                ..
            })
        ));
        assert!(
            sleeper.0.lock().expect("lock").is_empty(),
            "no sleep may be scheduled for an absurd hint"
        );
        // Direct delay computation is capped too.
        assert_eq!(
            cfg.delay_for_with_retry_after(0, 0.5, Some(Duration::from_secs(999_999))),
            MAX_RETRY_AFTER
        );
    }

    #[test]
    fn retryable_classification() {
        assert!(ProviderHttpError::new(Some(429), "limited").is_retryable());
        assert!(ProviderHttpError::new(Some(503), "down").is_retryable());
        assert!(!ProviderHttpError::new(Some(400), "bad").is_retryable());
        assert!(!ProviderHttpError::new(Some(401), "unauthorized").is_retryable());
        assert!(!ProviderHttpError::new(Some(404), "missing").is_retryable());
        assert!(ProviderHttpError::new(None, "stream error: connection reset").is_retryable());
        assert!(!ProviderHttpError::new(None, "api key missing").is_retryable());
    }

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

    #[tokio::test]
    async fn retry_after_is_a_minimum_delay() {
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let cfg = RetryConfig {
            max_attempts: 3,
            base_delay: Duration::from_millis(200),
            max_delay: Duration::from_secs(10),
            jitter: 0.0,
            ..RetryConfig::default()
        };
        let calls = Arc::new(Mutex::new(0u32));
        let calls2 = Arc::clone(&calls);
        let out: Result<&str> = retry_http(
            &cfg,
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| {
                let calls = Arc::clone(&calls2);
                async move {
                    let mut n = calls.lock().expect("lock");
                    *n += 1;
                    if *n < 3 {
                        Err(ProviderHttpError {
                            status: Some(429),
                            message: "rate limited".into(),
                            retry_after: Some(Duration::from_secs(7)),
                        })
                    } else {
                        Ok("done")
                    }
                }
            },
        )
        .await;
        assert_eq!(out.expect("ok"), "done");
        let sleeps = sleeper.0.lock().expect("lock").clone();
        assert_eq!(
            sleeps,
            vec![Duration::from_secs(7), Duration::from_secs(7)],
            "Retry-After (7s) beats the 200ms/400ms backoff both times"
        );
    }

    #[tokio::test]
    async fn non_retryable_status_fails_after_one_attempt() {
        let sleeper = Arc::new(RecordingSleeper::default());
        let jitter: Arc<dyn JitterSource> = Arc::new(FixedJitter(0.5));
        let cfg = RetryConfig::default();
        let calls = Arc::new(Mutex::new(0u32));
        let calls2 = Arc::clone(&calls);
        let out: Result<()> = retry_http(
            &cfg,
            &(sleeper.clone() as Arc<dyn Sleeper>),
            &jitter,
            |_attempt| {
                let calls = Arc::clone(&calls2);
                async move {
                    *calls.lock().expect("lock") += 1;
                    Err(ProviderHttpError::new(Some(400), "bad request"))
                }
            },
        )
        .await;
        assert!(matches!(
            out,
            Err(PrimeCortexError::ProviderDetailed {
                status: Some(400),
                ..
            })
        ));
        assert_eq!(*calls.lock().expect("lock"), 1);
        assert!(sleeper.0.lock().expect("lock").is_empty());
    }
}
