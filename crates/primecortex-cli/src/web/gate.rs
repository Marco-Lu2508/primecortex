//! Approval gating (3-stage tool approvals over the SSE/browser
//! channel) and the bearer-token gate for `/api/*`.

use super::routes::remote::device_credential;
use super::*;

/// 3-stage tool approval mode (composer safety selector).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// Ask before every gated (`requires_approval`) tool call.
    Ask = 0,
    /// Auto-approve local workspace edits/git/vault/canvas; still ask for shell, browser, network writes.
    WorkspaceAuto = 1,
    /// Auto-approve every tool call without pausing ("Uneingeschränkter Zugriff").
    FullAuto = 2,
}

impl ApprovalMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::WorkspaceAuto => "workspace",
            Self::FullAuto => "full_auto",
        }
    }

    #[must_use]
    pub fn from_str_lossy(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "workspace" | "workspace_auto" | "auto-edit" => Self::WorkspaceAuto,
            "full_auto" | "full-auto" | "unrestricted" | "yolo" => Self::FullAuto,
            _ => Self::Ask,
        }
    }

    pub(crate) fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::WorkspaceAuto,
            2 => Self::FullAuto,
            _ => Self::Ask,
        }
    }

    pub(crate) fn auto_approves(self, tool: &str) -> bool {
        match self {
            Self::Ask => false,
            Self::FullAuto => true,
            Self::WorkspaceAuto => {
                tool.starts_with("fs.")
                    || tool.starts_with("edit.")
                    || tool.starts_with("git.")
                    || tool.starts_with("vault.")
                    || tool.starts_with("canvas.")
                    || tool.starts_with("todo.")
            }
        }
    }
}

/// One parked approval ask: `(session_id, tool, arguments, responder)`.
type PendingApproval = (String, String, serde_json::Value, oneshot::Sender<bool>);

/// One parked browser-permission ask (row B4): the person picks
/// once / this site / all sites / decline, a four-way string the
/// bool approval channel cannot carry.
pub(crate) struct PendingPerm {
    pub(crate) session_id: String,
    pub(crate) arguments: serde_json::Value,
    pub(crate) resp: oneshot::Sender<String>,
}

/// Approval hub: gated-tool asks park here until the browser (or a
/// test) answers via `POST /api/sessions/:id/approve`. Each pending
/// entry remembers its owning session so per-session consumers
/// (the idle watchdog) do not count other sessions' approvals.
#[derive(Default)]
pub struct ApprovalHub {
    pub(crate) pending: Mutex<HashMap<String, PendingApproval>>,
    pub(crate) mode: std::sync::atomic::AtomicU8,
    /// Optional data dir for saved exact-args approvals
    /// (`remember` answers): set from the web builder's data dir.
    /// `None` = remembered answers are plain one-time approvals.
    pub(crate) remember_dir: std::sync::Mutex<Option<std::path::PathBuf>>,
    /// Approval wait bound in seconds (`0` = unbounded, the chat
    /// surface default). Stateless surfaces (OpenAI-compat, A2A)
    /// set a finite bound on their ephemeral hub so a gated tool
    /// call can never park a turn forever (WEB-6).
    pub(crate) wait_timeout_secs: std::sync::atomic::AtomicU64,
    /// Parked browser-permission asks by id (row B4).
    pub(crate) pending_perm: std::sync::Mutex<HashMap<String, PendingPerm>>,
}

/// See [`ApprovalHub::questions_of_turn`].
pub(crate) struct TurnQuestions(std::sync::Arc<ApprovalHub>, String);

impl Drop for TurnQuestions {
    fn drop(&mut self) {
        if let Ok(mut map) = self.0.pending_perm.lock() {
            map.retain(|_, p| p.session_id != self.1);
        }
    }
}

impl ApprovalHub {
    /// Return the active approval mode.
    #[must_use]
    pub fn mode(&self) -> ApprovalMode {
        ApprovalMode::from_u8(self.mode.load(std::sync::atomic::Ordering::Relaxed))
    }

    /// Update the active approval mode live.
    pub fn set_mode(&self, mode: ApprovalMode) {
        self.mode
            .store(mode as u8, std::sync::atomic::Ordering::Relaxed);
    }

    /// Bound how long [`HubApprover::approve`] may park waiting
    /// for an answer (`0` = unbounded; stateless surfaces only).
    pub fn set_wait_timeout_secs(&self, secs: u64) {
        self.wait_timeout_secs
            .store(secs, std::sync::atomic::Ordering::Relaxed);
    }

    /// Drop a pending approval without answering it (timeout path).
    pub(crate) fn remove_pending(&self, approval_id: &str) {
        if let Ok(mut map) = self.pending.try_lock() {
            map.remove(approval_id);
        }
    }

    /// Register a pending approval for `session_id` and return its
    /// id + receiver. The responder is dropped (deny) when nobody
    /// answers. The pending entry carries no tool arguments
    /// (`null`); production asks use
    /// [`ApprovalHub::register_with_args`] so a remembered answer
    /// can save the exact call.
    #[cfg(test)]
    pub(crate) fn register(
        &self,
        session_id: &str,
        tool: &str,
    ) -> (String, oneshot::Receiver<bool>) {
        self.register_with_args(session_id, tool, serde_json::Value::Null)
    }

    /// Like [`ApprovalHub::register`], keeping the exact tool and
    /// arguments so [`ApprovalHub::answer_remembered`] can save
    /// an exact-args rule for this identical call.
    pub(crate) fn register_with_args(
        &self,
        session_id: &str,
        tool: &str,
        arguments: serde_json::Value,
    ) -> (String, oneshot::Receiver<bool>) {
        let id = format!("{}-{}", tool, uuid::Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        // try_lock-free path: register() is called from the approver
        // future which already holds no lock; blocking is fine here
        // because the map is only ever held for insert/remove.
        if let Ok(mut map) = self.pending.try_lock() {
            map.insert(
                id.clone(),
                (session_id.to_owned(), tool.to_owned(), arguments, tx),
            );
        }
        (id, rx)
    }

    /// Number of approvals currently waiting for a user answer.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        self.pending.try_lock().map_or(0, |m| m.len())
    }

    /// Whether a question still waits for its answer.
    #[must_use]
    pub fn is_open(&self, approval_id: &str) -> bool {
        // Busy for a moment: rather show a question once too often.
        self.pending
            .try_lock()
            .map_or(true, |m| m.contains_key(approval_id))
            || self
                .pending_perm
                .lock()
                .is_ok_and(|m| m.contains_key(approval_id))
    }

    /// Number of approvals waiting for `session_id` specifically:
    /// other sessions' pending approvals never count here.
    #[must_use]
    pub fn pending_count_for_session(&self, session_id: &str) -> usize {
        self.pending.try_lock().map_or(0, |m| {
            m.values()
                .filter(|(sid, _, _, _)| sid == session_id)
                .count()
        }) + self.pending_perm.lock().map_or(0, |m| {
            m.values().filter(|p| p.session_id == session_id).count()
        })
    }

    /// Take the open browser questions of `session_id` back when the
    /// returned value goes: with the turn, however it ends.
    pub(crate) fn questions_of_turn(
        self: &std::sync::Arc<Self>,
        session_id: &str,
    ) -> TurnQuestions {
        TurnQuestions(std::sync::Arc::clone(self), session_id.to_owned())
    }

    /// Register a browser-permission ask; returns its id + receiver.
    pub(crate) fn register_perm(
        &self,
        session_id: &str,
        arguments: serde_json::Value,
    ) -> (String, oneshot::Receiver<String>) {
        let id = format!("browser.permission-{}", uuid::Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.pending_perm.lock() {
            map.insert(
                id.clone(),
                PendingPerm {
                    session_id: session_id.to_owned(),
                    arguments,
                    resp: tx,
                },
            );
        }
        (id, rx)
    }

    /// Answer a browser-permission ask with a wire choice
    /// (`once`/`site`/`all`/`decline`). Unknown values decline.
    pub fn answer_perm(&self, approval_id: &str, choice: &str) -> bool {
        let choice = match choice {
            "once" | "site" | "all" => choice.to_owned(),
            _ => "decline".to_owned(),
        };
        let entry = self
            .pending_perm
            .lock()
            .ok()
            .and_then(|mut m| m.remove(approval_id));
        match entry {
            Some(p) => p.resp.send(choice).is_ok(),
            None => false,
        }
    }

    /// Snapshot of parked permission asks for the UI poller.
    #[must_use]
    pub fn pending_perms(&self) -> Vec<serde_json::Value> {
        match self.pending_perm.lock() {
            Ok(map) => map
                .iter()
                .map(|(id, p)| {
                    let mut v = p.arguments.clone();
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("approval_id".into(), serde_json::json!(id));
                        obj.insert("session_id".into(), serde_json::json!(p.session_id));
                    }
                    v
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    }

    /// Set the data dir remembered approvals save into
    /// (`<dir>/rules.toml`, exact-args rules only).
    pub fn set_remember_dir(&self, dir: std::path::PathBuf) {
        if let Ok(mut slot) = self.remember_dir.lock() {
            *slot = Some(dir);
        }
    }

    /// Answer a pending approval. `false` when unknown/expired.
    pub fn answer(&self, approval_id: &str, approved: bool) -> bool {
        self.answer_remembered(approval_id, approved, false)
    }

    /// Answer a pending approval, optionally remembering it: when
    /// `approved && remember` and a remember dir is configured,
    /// an exact-args `Allow` rule for the pending `(tool,
    /// arguments)` is appended to `<remember_dir>/rules.toml`
    /// before the approval is delivered. A save failure is
    /// warned on stderr and never turns the approval into a
    /// denial. `false` when unknown/expired.
    pub fn answer_remembered(&self, approval_id: &str, approved: bool, remember: bool) -> bool {
        let entry = match self.pending.try_lock() {
            Ok(mut map) => map.remove(approval_id),
            Err(_) => None,
        };
        match entry {
            Some((_session_id, tool, arguments, tx)) => {
                if approved
                    && remember
                    && let Some(dir) = self.remember_dir.lock().ok().and_then(|slot| slot.clone())
                    && let Err(e) = crate::remember_exact_approval(&dir, &tool, &arguments)
                {
                    eprintln!("primecortex: WARN could not save always-allow rule for {tool}: {e}");
                }
                tx.send(approved).is_ok()
            }
            None => false,
        }
    }
}

pub(crate) struct HubApprover {
    pub(crate) hub: Arc<ApprovalHub>,
    pub(crate) events: mpsc::Sender<TurnUiEvent>,
}

#[async_trait::async_trait]
impl AsyncApprover for HubApprover {
    async fn approve(&self, session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        if self.hub.mode().auto_approves(tool) || only_hands_over(tool, arguments) {
            return true;
        }
        let approved = self.ask(session_id, tool, arguments).await;
        if approved && tool.starts_with("browser.") {
            // The question showed the address, so it is not asked again.
            for url in addresses(arguments) {
                primecortex_tools::builtins::browser_perm::allow_once(session_id, url);
            }
        }
        approved
    }

    /// Save an exact-args rule for this call into the hub's
    /// remember dir (data-dir `rules.toml` only); no-op when no
    /// remember dir is configured. The remembered-answer path in
    /// production is `answer_remembered`; this trait override is
    /// the same save for hosts that call it directly.
    fn remember_approval(&self, tool: &str, arguments: &serde_json::Value) {
        let dir = self
            .hub
            .remember_dir
            .lock()
            .ok()
            .and_then(|slot| slot.clone());
        if let Some(dir) = dir
            && let Err(e) = crate::remember_exact_approval(&dir, tool, arguments)
        {
            eprintln!("primecortex: WARN could not save always-allow rule for {tool}: {e}");
        }
    }
}

impl HubApprover {
    async fn ask(&self, session_id: &str, tool: &str, arguments: &serde_json::Value) -> bool {
        let (id, rx) = self
            .hub
            .register_with_args(session_id, tool, arguments.clone());
        let _ = self
            .events
            .send(TurnUiEvent::ApprovalRequested {
                approval_id: id.clone(),
                tool: tool.to_owned(),
                arguments: arguments.clone(),
            })
            .await;
        // WEB-6: stateless surfaces bound the wait (their clients
        // cannot answer approvals); the chat hub defaults to
        // unbounded (`0`) and keeps its watchdog behaviour.
        let wait_secs = self
            .hub
            .wait_timeout_secs
            .load(std::sync::atomic::Ordering::Relaxed);
        if wait_secs > 0 {
            match tokio::time::timeout(std::time::Duration::from_secs(wait_secs), rx).await {
                Ok(r) => r.unwrap_or(false),
                Err(_) => {
                    self.hub.remove_pending(&id);
                    false
                }
            }
        } else {
            rx.await.unwrap_or(false)
        }
    }
}

fn actions(arguments: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    arguments["actions"].as_array().into_iter().flatten()
}

/// Handing the browser to the user changes nothing, and it asks them
/// itself.
fn only_hands_over(tool: &str, arguments: &serde_json::Value) -> bool {
    tool == "browser.cua"
        && actions(arguments).next().is_some()
        && actions(arguments).all(|a| a["type"] == "mark_handoff")
}

/// Addresses named in a browser call.
fn addresses(arguments: &serde_json::Value) -> impl Iterator<Item = &str> {
    std::iter::once(arguments)
        .chain(actions(arguments))
        .filter_map(|v| v["url"].as_str())
}

/// Approval wait bound for stateless surfaces in seconds
/// (`PRIMECORTEX_WEB_APPROVAL_TIMEOUT_SECS`, default 60).
pub(crate) fn stateless_approval_timeout_secs() -> u64 {
    std::env::var("PRIMECORTEX_WEB_APPROVAL_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(60)
}

/// A per-request approval hub for stateless turns (WEB-6): same
/// mode (and remember dir) as the shared chat hub, but approvals
/// nobody can answer (OpenAI/A2A clients) time out and deny
/// instead of parking the turn forever.
pub(crate) fn ephemeral_approvals(state: &WebState) -> Arc<ApprovalHub> {
    let hub = Arc::new(ApprovalHub::default());
    hub.set_mode(state.approvals.mode());
    let dir = state
        .approvals
        .remember_dir
        .lock()
        .ok()
        .and_then(|slot| slot.clone());
    if let Some(dir) = dir {
        hub.set_remember_dir(dir);
    }
    hub.set_wait_timeout_secs(stateless_approval_timeout_secs());
    hub
}

/// Token from `PRIMECORTEX_WEB_TOKEN` (empty = unset).
#[must_use]
pub fn web_token_from_env() -> Option<String> {
    std::env::var(WEB_TOKEN_ENV)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

/// Whether a paired-device credential may pass the gate for this
/// request (WEB-1): device credentials are scoped to the remote
/// surfaces only — the live transcript stream, steer messages,
/// and the device list. Every other `/api/*` or `/v1/*` route
/// requires the global token, a session cookie, or a ticket.
pub(crate) fn device_credential_allowed(method: &axum::http::Method, path: &str) -> bool {
    if path == "/api/remote/devices" {
        return *method == axum::http::Method::GET;
    }
    let Some(rest) = path.strip_prefix("/api/sessions/") else {
        return false;
    };
    let segment = |suffix: &str| {
        rest.strip_suffix(suffix)
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    };
    (*method == axum::http::Method::GET && segment("/remote-stream"))
        || (*method == axum::http::Method::POST && segment("/steer"))
}

/// Bearer-token gate for `/api/*` and `/v1/*`. Open when no token is
/// configured (loopback containment is the documented posture);
/// constant-time-ish compare is unnecessary for a local token but
/// the check is exact-match on the full header value.
pub(crate) async fn token_gate(
    State(state): State<Arc<WebState>>,
    req: Request<Body>,
    next: Next,
) -> Response {
    // A live paired-device credential passes ONLY on its scoped
    // remote surfaces (WEB-1); everywhere else it is not a
    // credential at all and the normal proofs below apply.
    if device_credential_allowed(req.method(), req.uri().path())
        && let Some(cred) = device_credential(req.headers())
        && state.remote.credential_valid(&cred).await
    {
        return next.run(req).await;
    }
    // Solo-First: when no auth method is configured, allow all requests.
    if !state.auth.is_auth_required(state.token.as_deref()) {
        return next.run(req).await;
    }
    // 1. Single-use scoped WebSocket ticket (minted from an already
    //    authenticated session via POST /api/ws-ticket or /api/live/ticket).
    //    The legacy global `?token=` query credential is gone.
    if super::ratelimit::consume_ws_ticket(&state, req.uri()).await {
        return next.run(req).await;
    }
    // 2. Bearer / X-PrimeCortex-Token header (if PRIMECORTEX_WEB_TOKEN is configured)
    if let Some(expected) = state.token.as_deref()
        && token_matches(req.headers(), expected)
    {
        return next.run(req).await;
    }
    // 3. HttpOnly Session Cookie (`pc_session`) — critical for <img>/<video>/<audio>/SSE/WS
    if state
        .auth
        .user_from_cookie_header(req.headers())
        .await
        .is_some()
    {
        return next.run(req).await;
    }
    // 4. Optional Trusted-Reverse-Proxy SSO Header (only if explicitly configured + peer IP in CIDR)
    let peer_ip = req
        .extensions()
        .get::<axum::extract::ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip());
    if state
        .auth
        .user_from_trusted_proxy(req.headers(), peer_ip)
        .is_some()
    {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(serde_json::json!({
            "error": "unauthorized: please sign in via /api/auth/login, OIDC SSO, or Bearer/X-PrimeCortex-Token"
        })),
    )
        .into_response()
}

/// Constant-time equality without a length early-return: the loop
/// always scans the longer input and folds the length difference
/// into the accumulator.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let lx = a.len() ^ b.len();
    let mut diff = (lx | (lx >> 8) | (lx >> 16) | (lx >> 24) | (lx >> 32)) as u8;
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn token_matches(headers: &HeaderMap, expected: &str) -> bool {
    let bearer_ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.strip_prefix("Bearer ")
                .is_some_and(|t| constant_time_eq(t.trim().as_bytes(), expected.as_bytes()))
        });
    let header_ok = headers
        .get("x-primecortex-token")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| constant_time_eq(v.trim().as_bytes(), expected.as_bytes()));
    bearer_ok || header_ok
}

/// Prevent Cross-Site WebSocket Hijacking (CSWSH): whenever a browser
/// sends an `Origin` header on a WebSocket upgrade, its `host[:port]`
/// authority MUST name an allowed host (fail-closed -> 403). Without
/// an `Origin`, cookie-authenticated upgrades are rejected (a browser
/// WS always sends Origin; its absence with ambient cookies is the
/// hijack shape); ticket/bearer-authenticated non-browser upgrades
/// without Origin pass to the auth gate.
pub(crate) async fn validate_ws_origin(
    state: &WebState,
    headers: &HeaderMap,
) -> Result<(), (StatusCode, Json<serde_json::Value>)> {
    let Some(origin_val) = headers.get(header::ORIGIN) else {
        if state.auth.user_from_cookie_header(headers).await.is_some() {
            return Err(err_json(
                StatusCode::FORBIDDEN,
                "forbidden: WebSocket upgrade without Origin rejected for cookie-authenticated requests",
            ));
        }
        return Ok(());
    };
    let origin_str = origin_val.to_str().map_err(|_| {
        err_json(
            StatusCode::FORBIDDEN,
            "forbidden: invalid WebSocket Origin header",
        )
    })?;
    let origin_authority = origin_str
        .strip_prefix("http://")
        .or_else(|| origin_str.strip_prefix("https://"))
        .and_then(|rest| rest.split('/').next())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            err_json(
                StatusCode::FORBIDDEN,
                "forbidden: untrusted WebSocket Origin",
            )
        })?;
    if !super::security::allowed_hosts(state)
        .contains(&super::security::host_of_authority(origin_authority))
    {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "forbidden: WebSocket Origin is not an allowed host (CSWSH blocked)",
        ));
    }
    // WEB-7: the Origin authority must also match this request's
    // Host authority exactly (host + effective port), not merely
    // name some allowed host on some other local port.
    let host_hdr = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if !host_hdr.is_some_and(|host| super::security::origin_matches_host(origin_str, host)) {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "forbidden: WebSocket Origin does not match the request Host (CSWSH blocked)",
        ));
    }
    Ok(())
}

/// Resolve the acting user id for audit/step-up: session cookie user,
/// else the global-token identity, else trusted-proxy identity.
pub(crate) async fn current_user_id(
    state: &WebState,
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
) -> Option<String> {
    if let Some(user) = state.auth.user_from_cookie_header(headers).await {
        return Some(user.id);
    }
    if let Some(expected) = state.token.as_deref()
        && token_matches(headers, expected)
    {
        return Some("token".to_owned());
    }
    state
        .auth
        .user_from_trusted_proxy(headers, peer_ip)
        .map(|u| u.id)
}

/// Optional peer IP of the current request (never rejects).
/// Handlers that rate-limit by IP or resolve trusted-proxy identity
/// take this instead of `Option<ConnectInfo<_>>`, which is not a
/// valid axum extractor (its rejection is not `Infallible`).
pub struct PeerAddr(pub Option<std::net::IpAddr>);

impl<S> axum::extract::FromRequestParts<S> for PeerAddr
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(
        parts: &mut axum::http::request::Parts,
        _state: &S,
    ) -> Result<Self, Self::Rejection> {
        Ok(Self(
            parts
                .extensions
                .get::<axum::extract::ConnectInfo<SocketAddr>>()
                .map(|ci| ci.0.ip()),
        ))
    }
}

/// Privileged-action step-up satisfied? Fresh re-auth (recorded by
/// `POST /api/auth/step-up` within 5 min for this user), the window of
/// the desktop app (it holds a random key that web pages, the agent and
/// other programs do not have), or the operator env
/// `PRIMECORTEX_ALLOW_FULL_AUTO=1`.
pub(crate) async fn step_up_satisfied(
    state: &WebState,
    headers: &HeaderMap,
    peer_ip: Option<std::net::IpAddr>,
) -> bool {
    if state.allow_privileged || is_desktop_owner(state, headers) {
        return true;
    }
    match current_user_id(state, headers, peer_ip).await {
        Some(uid) => state.auth.step_up_fresh(&uid).await,
        None => false,
    }
}

/// Header with the key the desktop app gives its own window.
const OWNER_KEY_HEADER: &str = "x-primecortex-owner";
/// The same key, handed to the backend at launch.
pub(crate) const OWNER_KEY_ENV: &str = "PRIMECORTEX_DESKTOP_OWNER_KEY";

fn is_desktop_owner(state: &WebState, headers: &HeaderMap) -> bool {
    let (Some(expected), Some(given)) = (state.owner_key.as_deref(), headers.get(OWNER_KEY_HEADER))
    else {
        return false;
    };
    // A short key would mean a broken launch, not a weak password.
    expected.len() >= 32 && constant_time_eq(given.as_bytes(), expected.as_bytes())
}

/// Answer for an action that needs [`step_up_satisfied`]. The UI reacts to
/// `code`: it asks for the password, or says what is missing.
pub(crate) fn step_up_required(what: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(serde_json::json!({
            "error": format!(
                "{what} requires step-up authentication (POST /api/auth/step-up) or PRIMECORTEX_ALLOW_FULL_AUTO=1"
            ),
            "code": "step_up_required",
        })),
    )
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    #[test]
    fn one_question_per_browser_action() {
        let call = serde_json::json!({
            "url": "https://a.example/",
            "actions": [{ "type": "goto", "url": "https://b.example/" }, { "type": "wait" }]
        });
        let named: Vec<&str> = addresses(&call).collect();
        assert_eq!(named, ["https://a.example/", "https://b.example/"]);
        let hand_over = serde_json::json!({ "actions": [{ "type": "mark_handoff" }] });
        assert!(only_hands_over("browser.cua", &hand_over));
        assert!(!only_hands_over("browser.run", &hand_over));
        assert!(!only_hands_over("browser.cua", &call));
        let nothing = serde_json::json!({ "actions": [] });
        assert!(!only_hands_over("browser.cua", &nothing));
    }

    #[tokio::test]
    async fn browser_questions_end_with_their_turn() {
        let hub = std::sync::Arc::new(ApprovalHub::default());
        let turn = hub.questions_of_turn("a");
        let (_, mine) = hub.register_perm("a", serde_json::json!({}));
        let (_, _other) = hub.register_perm("b", serde_json::json!({}));
        assert_eq!(hub.pending_count_for_session("a"), 1, "the turn waits");
        drop(turn);
        assert!(mine.await.is_err(), "nobody answered");
        assert_eq!(hub.pending_perms().len(), 1, "the other chat still asks");
    }

    /// WEB-1: device credentials are scoped to remote surfaces.
    #[test]
    fn device_credential_allowed_only_on_remote_surfaces() {
        use axum::http::Method;
        let id = "550e8400-e29b-41d4-a716-446655440000";
        assert!(device_credential_allowed(
            &Method::GET,
            &format!("/api/sessions/{id}/remote-stream")
        ));
        assert!(device_credential_allowed(
            &Method::POST,
            &format!("/api/sessions/{id}/steer")
        ));
        assert!(device_credential_allowed(
            &Method::GET,
            "/api/remote/devices"
        ));
        // Everything else (incl. the same paths with wrong verbs or
        // nested segments) is not a device surface.
        assert!(!device_credential_allowed(
            &Method::GET,
            "/api/terminal/sessions"
        ));
        assert!(!device_credential_allowed(
            &Method::POST,
            &format!("/api/sessions/{id}/chat")
        ));
        assert!(!device_credential_allowed(
            &Method::POST,
            &format!("/api/sessions/{id}/approve")
        ));
        assert!(!device_credential_allowed(
            &Method::GET,
            &format!("/api/sessions/{id}/steer")
        ));
        assert!(!device_credential_allowed(
            &Method::DELETE,
            "/api/remote/devices"
        ));
        assert!(!device_credential_allowed(
            &Method::GET,
            &format!("/api/sessions/{id}/extra/remote-stream")
        ));
        assert!(!device_credential_allowed(
            &Method::GET,
            "/v1/chat/completions"
        ));
    }
    #[tokio::test]
    async fn remembered_answer_saves_exact_args_rule_and_plain_answer_does_not() {
        use primecortex_core::rules::PolicyRuleSet;
        let base = std::env::temp_dir().join(format!(
            "pcx4-hub-remember-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        let hub = ApprovalHub::default();
        hub.set_remember_dir(base.clone());
        let args = serde_json::json!({"command": "echo *"});
        // Plain answer: approved once, nothing saved.
        let (id, rx) = hub.register_with_args("sess-1", "shell.run", args.clone());
        assert!(hub.answer(&id, true));
        assert!(rx.await.expect("receiver"));
        assert!(
            !PolicyRuleSet::data_dir_rules_path(&base).exists(),
            "plain yes must not save a rule"
        );
        // Remembered answer: approved AND exact rule saved.
        let (id, rx) = hub.register_with_args("sess-1", "shell.run", args.clone());
        assert!(hub.answer_remembered(&id, true, true));
        assert!(rx.await.expect("receiver"));
        let set = PolicyRuleSet::load_default(Some(&base), None).expect("load saved");
        assert_eq!(set.rules.len(), 1);
        assert_eq!(
            set.evaluate_for_decision("shell.run", Some(&args), true),
            Some(primecortex_core::GuardrailDecision::Allow)
        );
        // Denied+remembered saves nothing.
        let (id, rx) = hub.register_with_args("sess-1", "shell.run", args.clone());
        assert!(hub.answer_remembered(&id, false, true));
        assert!(!rx.await.expect("receiver"));
        let set = PolicyRuleSet::load_default(Some(&base), None).expect("reload");
        assert_eq!(set.rules.len(), 1, "denied answer must not save");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// WEB-6: with a wait bound set (stateless surfaces), an
    /// unanswered approval denies after the bound and clears its
    /// pending entry instead of parking forever.
    #[tokio::test]
    async fn approver_wait_timeout_denies_and_clears_pending() {
        let hub = Arc::new(ApprovalHub::default());
        hub.set_wait_timeout_secs(1);
        let (tx, _rx) = mpsc::channel::<TurnUiEvent>(8);
        let approver = HubApprover {
            hub: Arc::clone(&hub),
            events: tx,
        };
        let started = std::time::Instant::now();
        let approved = approver
            .approve("sess-1", "shell.run", &serde_json::json!({"command": "ls"}))
            .await;
        assert!(!approved, "timed-out approval must deny");
        assert!(
            started.elapsed() >= std::time::Duration::from_secs(1),
            "denial must come from the timeout, not instantly"
        );
        assert_eq!(hub.pending_count(), 0, "timed-out entry must be cleared");
    }
}
