//! Bounded wait primitive (`browser.wait`, plus the `wait_for`
//! action inside `browser.run`): polls the live page until a
//! condition holds or the timeout runs out, in ONE tool call — the
//! delayed-content pattern no longer costs one model step per poll.
//!
//! Conditions: visible text, a CSS selector, a URL substring, a URL
//! change since the wait started, or network idle (document
//! `readyState === 'complete'`). Multiple conditions must all hold.
//! The timeout is bounded: default [`WAIT_DEFAULT_TIMEOUT_MS`],
//! maximum [`WAIT_MAX_TIMEOUT_MS`]. The result reports honest
//! status (`satisfied` true/false) either way; a timeout is data
//! for the caller, not a fabricated success.
use super::*;
use async_trait::async_trait;

/// Default wait timeout in ms (≤ 10 s).
pub(crate) const WAIT_DEFAULT_TIMEOUT_MS: u64 = 10_000;
/// Hard cap on any wait timeout in ms (30 s).
pub(crate) const WAIT_MAX_TIMEOUT_MS: u64 = 30_000;
/// Poll cadence while waiting.
pub(crate) const WAIT_POLL_MS: u64 = 75;

/// One parsed wait condition set (all present conditions must hold).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WaitCondition {
    pub(crate) text: Option<String>,
    pub(crate) selector: Option<String>,
    pub(crate) url_contains: Option<String>,
    pub(crate) url_changed: bool,
    pub(crate) network_idle: bool,
}

impl WaitCondition {
    /// Parse from a JSON arguments/action object. Recognised keys:
    /// `text`, `selector`, `url_contains`, `url_changed`,
    /// `network_idle`. At least one condition is required.
    pub(crate) fn from_value(args: &serde_json::Value) -> Result<Self> {
        let cond = Self {
            text: optional_string(args, "text")?.filter(|s| !s.is_empty()),
            selector: optional_string(args, "selector")?.filter(|s| !s.is_empty()),
            url_contains: optional_string(args, "url_contains")?.filter(|s| !s.is_empty()),
            url_changed: optional_bool(args, "url_changed", false)?,
            network_idle: optional_bool(args, "network_idle", false)?,
        };
        if cond.text.is_none()
            && cond.selector.is_none()
            && cond.url_contains.is_none()
            && !cond.url_changed
            && !cond.network_idle
        {
            return Err(PrimeCortexError::InvalidInput(
                "browser.wait: at least one condition is required (`text`, `selector`, \
                 `url_contains`, `url_changed` or `network_idle`)"
                    .into(),
            ));
        }
        Ok(cond)
    }

    /// Human-readable summary naming every requested condition.
    #[must_use]
    pub(crate) fn describe(&self) -> String {
        let mut parts = Vec::new();
        if let Some(t) = &self.text {
            parts.push(format!("text {t:?}"));
        }
        if let Some(s) = &self.selector {
            parts.push(format!("selector {s:?}"));
        }
        if let Some(u) = &self.url_contains {
            parts.push(format!("url_contains {u:?}"));
        }
        if self.url_changed {
            parts.push("url_changed".to_owned());
        }
        if self.network_idle {
            parts.push("network_idle".to_owned());
        }
        parts.join(" AND ")
    }

    fn checks(&self, start_url: &str) -> Vec<String> {
        let mut exprs = Vec::new();
        if let Some(t) = &self.text {
            let needle = serde_json::to_string(t).unwrap_or_else(|_| "\"\"".into());
            exprs.push(format!(
                "(() => {{ const pcx_wait_check = 'text'; const n = {needle}; \
                 return document.body && document.body.innerText.includes(n) ? 'true' : 'false'; }})()"
            ));
        }
        if let Some(sel) = &self.selector {
            let sel_json = serde_json::to_string(sel).unwrap_or_else(|_| "\"\"".into());
            exprs.push(format!(
                "(() => {{ const pcx_wait_check = 'selector'; \
                 try {{ const el = document.querySelector({sel_json}); \
                 const r = el ? el.getBoundingClientRect() : null; \
                 return el && r && r.width > 0 && r.height > 0 ? 'true' : 'false'; }} \
                 catch (_) {{ return 'false'; }} }})()"
            ));
        }
        if let Some(u) = &self.url_contains {
            let needle = serde_json::to_string(u).unwrap_or_else(|_| "\"\"".into());
            exprs.push(format!(
                "(() => {{ const pcx_wait_check = 'url_contains'; \
                 return location.href.includes({needle}) ? 'true' : 'false'; }})()"
            ));
        }
        if self.url_changed {
            let start = serde_json::to_string(start_url).unwrap_or_else(|_| "\"\"".into());
            exprs.push(format!(
                "(() => {{ const pcx_wait_check = 'url_changed'; \
                 return location.href !== {start} ? 'true' : 'false'; }})()"
            ));
        }
        if self.network_idle {
            exprs.push(
                "(() => { const pcx_wait_check = 'network_idle'; \
                 return document.readyState === 'complete' ? 'true' : 'false'; })()"
                    .to_owned(),
            );
        }
        exprs
    }
}

/// Clamp a requested timeout to the documented bounds (default when
/// absent or zero).
#[must_use]
pub(crate) fn clamp_wait_timeout_ms(requested: Option<u64>) -> u64 {
    match requested {
        Some(0) | None => WAIT_DEFAULT_TIMEOUT_MS,
        Some(ms) => ms.clamp(100, WAIT_MAX_TIMEOUT_MS),
    }
}

/// Outcome of one bounded wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WaitOutcome {
    pub(crate) satisfied: bool,
    pub(crate) waited_ms: u64,
    pub(crate) timeout_ms: u64,
}

/// Poll `cond` on the live session until it holds or `timeout_ms`
/// (already clamped by the caller) elapses. Checks run immediately,
/// then every [`WAIT_POLL_MS`].
pub(crate) async fn wait_for_condition(
    sess: &mut BrowserSession,
    cond: &WaitCondition,
    timeout_ms: u64,
) -> WaitOutcome {
    let start_url = eval_string(sess, "location.href").await.unwrap_or_default();
    let exprs = cond.checks(&start_url);
    let started = std::time::Instant::now();
    loop {
        let mut all = true;
        for expr in &exprs {
            if eval_string(sess, expr).await.as_deref() != Some("true") {
                all = false;
                break;
            }
        }
        let waited = started.elapsed().as_millis() as u64;
        if all {
            return WaitOutcome {
                satisfied: true,
                waited_ms: waited,
                timeout_ms,
            };
        }
        if waited >= timeout_ms {
            return WaitOutcome {
                satisfied: false,
                waited_ms: waited,
                timeout_ms,
            };
        }
        let remaining = timeout_ms.saturating_sub(waited);
        tokio::time::sleep(Duration::from_millis(WAIT_POLL_MS.min(remaining.max(1)))).await;
    }
}

/// `browser.wait` — bounded condition wait on an open session.
pub struct BrowserWaitTool;

#[async_trait]
impl Tool for BrowserWaitTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "browser.wait".to_owned(),
            description: "Wait (bounded, in ONE call) until the current page shows given text, \
                a visible CSS selector, a URL substring, a URL change, or network idle \
                (document complete). Polling happens here, not in model steps: a delayed \
                notice is one `browser.wait` plus one extraction, not a re-polling loop. \
                Default timeout 10000 ms, maximum 30000 ms. Returns honest status: \
                `satisfied` is false when the time ran out first. For multi-step flows \
                prefer a single `browser.run` with a `wait_for` action."
                .to_owned(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "session": {"type": "string", "description": "Optional browser session id (default: current agent session id)."},
                    "text": {"type": "string", "description": "Wait until visible page text contains this."},
                    "selector": {"type": "string", "description": "Wait until this CSS selector matches a visible element."},
                    "url_contains": {"type": "string", "description": "Wait until the page URL contains this substring."},
                    "url_changed": {"type": "boolean", "description": "Wait until the page URL differs from the URL at wait start."},
                    "network_idle": {"type": "boolean", "description": "Wait until document.readyState is complete."},
                    "timeout_ms": {"type": "integer", "description": "Timeout in ms (default 10000, max 30000)."}
                },
                "additionalProperties": false
            }),
            requires_approval: false,
            // Pure polling: no click, no navigation, no consent action.
            mutates: false,
        }
    }

    async fn run(&self, ctx: &ToolContext, arguments: serde_json::Value) -> Result<ToolOutput> {
        let key = session_key(ctx, &arguments);
        let cond = WaitCondition::from_value(&arguments)?;
        let timeout_ms =
            clamp_wait_timeout_ms(optional_usize(&arguments, "timeout_ms")?.map(|v| v as u64));
        let arc = get_owned_session(ctx, &key).await?;
        let mut sess = arc.lock().await;
        let outcome = wait_for_condition(&mut sess, &cond, timeout_ms).await;
        let url = eval_string(&mut sess, "location.href")
            .await
            .unwrap_or_default();
        Ok(ToolOutput::ok(serde_json::json!({
            "session": key,
            "satisfied": outcome.satisfied,
            "waited_ms": outcome.waited_ms,
            "timeout_ms": outcome.timeout_ms,
            "condition": cond.describe(),
            "url": url,
        })))
    }
}
