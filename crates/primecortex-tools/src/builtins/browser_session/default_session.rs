//! One default-session resolver for every `browser.*` tool, plus
//! tolerant browser argument keys (W5 T36).
//!
//! Resolver rule (explicit `session` always wins):
//! 1. the turn's last-used browser session for this agent session
//!    (recorded on every successful owned access and by the
//!    `browser.open`/`browser.open_profile` creators), else
//! 2. a session registered under the agent session id itself, else
//! 3. the `"shared"` session `browser.open` creates/reuses, while no
//!    other chat works in it (see `chat_session`), else
//! 4. a `NotFound` error naming `"shared"` — the session
//!    `browser.open` would create.
//!
//! The creators are the exception that defines the default:
//! `browser.open` without `session` creates/reuses `"shared"`, and
//! `browser.open_profile` without `session` launches under the
//! agent session id; both then record the result as last-used so
//! the following tools (snapshot/wait/find/run/cua/eval/
//! screenshot/close) resolve to it without restating `session`.
//! Ownership stays enforced by `get_owned_session`: resolving to a
//! key never serves another agent session's browser.
use super::*;

/// Registry key `browser.open` creates/reuses without `session`.
pub(crate) const SHARED_BROWSER_SESSION: &str = "shared";
/// Bound on remembered agent-session keys (cleared wholesale past it).
const LAST_BROWSER_SESSIONS_MAX: usize = 512;

static LAST_BROWSER_SESSIONS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn last_browser_sessions() -> &'static Mutex<HashMap<String, String>> {
    LAST_BROWSER_SESSIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record `key` as the last-used browser session for this agent
/// session (the turn's default for the next tool call).
pub(crate) fn remember_last_browser_session(ctx: &ToolContext, key: &str) {
    if key.is_empty() || ctx.session_id.is_empty() {
        return;
    }
    let mut table = match last_browser_sessions().lock() {
        Ok(t) => t,
        Err(poisoned) => poisoned.into_inner(),
    };
    if table.len() >= LAST_BROWSER_SESSIONS_MAX && !table.contains_key(&ctx.session_id) {
        table.clear();
    }
    table.insert(ctx.session_id.clone(), key.to_owned());
    drop(table);
    if key == SHARED_BROWSER_SESSION {
        claim_shared(ctx);
    }
}

/// Forget every agent session whose last-used key is `key` (its
/// browser session was just closed).
pub(crate) fn forget_last_browser_session(key: &str) {
    let mut table = match last_browser_sessions().lock() {
        Ok(t) => t,
        Err(poisoned) => poisoned.into_inner(),
    };
    table.retain(|_, v| v != key);
    drop(table);
    if key == SHARED_BROWSER_SESSION {
        release_shared();
    }
}

/// Forget all remembered defaults (every browser session is gone).
pub(crate) fn clear_last_browser_sessions() {
    let mut table = match last_browser_sessions().lock() {
        Ok(t) => t,
        Err(poisoned) => poisoned.into_inner(),
    };
    table.clear();
    drop(table);
    release_shared();
}

/// Browser session the agent of `session_id` works in right now.
#[must_use]
pub fn current_browser_session(session_id: &str) -> Option<String> {
    let ctx = ToolContext {
        cwd: String::new(),
        session_id: session_id.to_owned(),
    };
    last_browser_session(&ctx).filter(|key| session_registered(key))
}

pub(crate) fn last_browser_session(ctx: &ToolContext) -> Option<String> {
    let table = match last_browser_sessions().lock() {
        Ok(t) => t,
        Err(poisoned) => poisoned.into_inner(),
    };
    table.get(&ctx.session_id).cloned()
}

fn forget_last_for(ctx: &ToolContext) {
    let mut table = match last_browser_sessions().lock() {
        Ok(t) => t,
        Err(poisoned) => poisoned.into_inner(),
    };
    table.remove(&ctx.session_id);
}

fn session_registered(key: &str) -> bool {
    match sessions_table().lock() {
        Ok(t) => t.contains_key(key),
        Err(poisoned) => poisoned.into_inner().contains_key(key),
    }
}

/// Normalise one argument/action key: trim surrounding whitespace
/// and any trailing `:` (models sometimes emit `"change:"` or
/// `" timeout_ms: "`).
#[must_use]
pub(crate) fn normalize_browser_key(key: &str) -> String {
    let mut s = key.trim();
    loop {
        let t = s.trim_end_matches(':').trim_end();
        if t == s {
            return s.to_owned();
        }
        s = t;
    }
}

/// Copy a JSON object with every key normalised (non-objects pass
/// through unchanged; a key repeated after normalisation keeps the
/// later value, as JSON objects normally do).
#[must_use]
pub(crate) fn normalize_object_keys(value: &serde_json::Value) -> serde_json::Value {
    let Some(obj) = value.as_object() else {
        return value.clone();
    };
    let mut out = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        out.insert(normalize_browser_key(k), v.clone());
    }
    serde_json::Value::Object(out)
}

/// Unknown keys of `value` (after normalisation) vs `allowed`.
/// Non-objects have none (the tool's own errors apply).
#[must_use]
pub(crate) fn unknown_browser_keys(value: &serde_json::Value, allowed: &[&str]) -> Vec<String> {
    let Some(obj) = value.as_object() else {
        return Vec::new();
    };
    obj.keys()
        .map(|k| normalize_browser_key(k))
        .filter(|k| !allowed.contains(&k.as_str()))
        .collect()
}

/// The lenient warning for unknown keys (W5 T38): read-only
/// actions/tools ignore unknown keys and run with defaults,
/// surfacing this string in a `warnings` array.
#[must_use]
pub(crate) fn browser_unknown_key_warning(
    value: &serde_json::Value,
    allowed: &[&str],
) -> Option<String> {
    let unknown = unknown_browser_keys(value, allowed);
    if unknown.is_empty() {
        return None;
    }
    let names: Vec<String> = unknown.iter().map(|k| format!("`{k}`")).collect();
    Some(format!(
        "ignored unknown argument(s) {}; allowed keys: {}",
        names.join(", "),
        allowed.join(", ")
    ))
}

/// Reject keys outside `allowed` (after normalisation), naming the
/// unknown keys and the allowed list. Non-objects are left for the
/// tool's own argument errors.
pub(crate) fn reject_unknown_browser_keys(
    tool: &str,
    value: &serde_json::Value,
    allowed: &[&str],
) -> Result<()> {
    let unknown = unknown_browser_keys(value, allowed);
    if unknown.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = unknown.iter().map(|k| format!("`{k}`")).collect();
    Err(PrimeCortexError::InvalidInput(format!(
        "{tool}: unknown argument(s) {}; allowed keys: {}",
        names.join(", "),
        allowed.join(", ")
    )))
}

/// Normalise a browser tool's arguments and reject unknown keys.
pub(crate) fn normalize_browser_args(
    tool: &str,
    arguments: &serde_json::Value,
    allowed: &[&str],
) -> Result<serde_json::Value> {
    let normalized = normalize_object_keys(arguments);
    reject_unknown_browser_keys(tool, &normalized, allowed)?;
    Ok(normalized)
}

/// Normalise a read-only browser tool's arguments leniently
/// (W5 T38): unknown keys are ignored (the tool runs with
/// defaults) and returned as warning strings for a `warnings`
/// array in the result. Mutating tools keep
/// [`normalize_browser_args`] and stay strict.
pub(crate) fn normalize_browser_args_lenient(
    arguments: &serde_json::Value,
    allowed: &[&str],
) -> (serde_json::Value, Vec<String>) {
    let normalized = normalize_object_keys(arguments);
    let warnings = browser_unknown_key_warning(&normalized, allowed)
        .into_iter()
        .collect();
    (normalized, warnings)
}

/// The explicit `session` argument (key normalised, value trimmed),
/// when present and non-empty.
#[must_use]
pub(crate) fn explicit_browser_session(arguments: &serde_json::Value) -> Option<String> {
    let obj = arguments.as_object()?;
    for (k, v) in obj {
        if normalize_browser_key(k) == "session" {
            return v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }
    }
    None
}

/// Resolve the browser session key for one tool call: explicit
/// `session`, else the agent session's last-used live session,
/// else its own registered session, else `"shared"`, else a
/// `NotFound` naming the `"shared"` session `browser.open` would
/// create. Existence is checked here; ownership is enforced by
/// `get_owned_session` at access time.
pub(crate) fn resolve_browser_session(
    ctx: &ToolContext,
    arguments: &serde_json::Value,
) -> Result<String> {
    if let Some(key) = explicit_browser_session(arguments) {
        return Ok(key);
    }
    if let Some(key) = last_browser_session(ctx) {
        if session_registered(&key) {
            return Ok(key);
        }
        forget_last_for(ctx);
    }
    if session_registered(&ctx.session_id) {
        remember_last_browser_session(ctx, &ctx.session_id);
        return Ok(ctx.session_id.clone());
    }
    // Unless another chat works there.
    if session_registered(SHARED_BROWSER_SESSION) && shared_is_free(ctx) {
        remember_last_browser_session(ctx, SHARED_BROWSER_SESSION);
        return Ok(SHARED_BROWSER_SESSION.to_owned());
    }
    let key = new_session_key(ctx);
    Err(PrimeCortexError::NotFound(format!(
        "browser session {key:?} not found \
         (open one via browser.open or Workspace -> Live Browser)"
    )))
}

/// [`resolve_browser_session`] for tools that create the shared
/// session on demand (`browser.run`, `browser.find`, `browser.cua`
/// with an open/goto first action or a guarded `start_url`):
/// falls back to `"shared"`, or to the chat's own key while another
/// chat works there, instead of erroring when nothing is open yet. An explicit session is still returned as-is.
#[must_use]
pub(crate) fn resolve_browser_session_or_shared(
    ctx: &ToolContext,
    arguments: &serde_json::Value,
) -> String {
    resolve_browser_session(ctx, arguments).unwrap_or_else(|_| new_session_key(ctx))
}
