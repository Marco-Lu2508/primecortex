//! Shared web server state: `WebState`, live turn streams, remote
//! device pairing hub, and delegation-depth configuration.

use super::*;

/// Events kept for windows that join later.
const MAX_REPLAY: usize = 20_000;

/// Replayable broadcast handle for a detached background agent turn so closing the browser
/// never interrupts execution and reopening re-attaches to the live SSE stream seamlessly.
pub struct LiveTurnStream {
    /// Everything so far, for a window that joins later. Pieces of a text
    /// that follow each other are one entry.
    replay: std::sync::Mutex<Vec<TurnUiEvent>>,
    /// Message that started the turn.
    pub(crate) text: String,
    /// Length of the saved history before the turn. The turn saves its
    /// own steps while it runs; a window gets those from `replay`.
    pub(crate) from: std::sync::OnceLock<usize>,
    pub(crate) tx: tokio::sync::broadcast::Sender<String>,
    pub(crate) finished: std::sync::atomic::AtomicBool,
}

impl LiveTurnStream {
    pub(crate) fn new(text: &str) -> Arc<Self> {
        let (tx, _) = tokio::sync::broadcast::channel(512);
        Arc::new(Self {
            replay: std::sync::Mutex::new(Vec::new()),
            text: text.to_owned(),
            from: std::sync::OnceLock::new(),
            tx,
            finished: std::sync::atomic::AtomicBool::new(false),
        })
    }

    pub(crate) fn push(&self, event: TurnUiEvent) {
        let frame = super::routes::sse_frame(&event);
        let mut replay = self
            .replay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full = replay.len() >= MAX_REPLAY;
        match (replay.last_mut(), event) {
            (Some(TurnUiEvent::TextDelta(all)), TurnUiEvent::TextDelta(more))
            | (Some(TurnUiEvent::ThinkingDelta(all)), TurnUiEvent::ThinkingDelta(more)) => {
                all.push_str(&more);
            }
            (_, event) if !full => replay.push(event),
            // The end must arrive in any case.
            (_, event @ (TurnUiEvent::Done { .. } | TurnUiEvent::Error { .. })) => {
                replay.push(event);
            }
            _ => {}
        }
        // Sent under the lock, so that `join` misses and repeats nothing.
        let _ = self.tx.send(frame);
    }

    /// The events so far, and the frames from here on.
    pub(crate) fn join(&self) -> (Vec<TurnUiEvent>, tokio::sync::broadcast::Receiver<String>) {
        let replay = self
            .replay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (replay.clone(), self.tx.subscribe())
    }

    pub(crate) fn finish(&self) {
        self.finished
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.finished.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(crate) fn receiver_count(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// Web turn budgets (transport backstops; the agent's own
/// step/token budget is the primary bound):
/// - absolute cap `PRIMECORTEX_WEB_TURN_TIMEOUT_SECS` (default
///   24 h: only a backstop, long tasks run to completion),
/// - idle watchdog `PRIMECORTEX_WEB_TURN_IDLE_SECS` (default
///   600 s): a turn that emits no event (stream delta, tool
///   start/end, approval request) for this long is stopped; time
///   spent waiting on a pending user approval does not count.
pub(crate) const TURN_TIMEOUT_SECS: u64 = 24 * 3600;
/// Default idle window for the web turn watchdog (seconds).
pub(crate) const TURN_IDLE_SECS: u64 = 600;

/// Absolute web turn cap in seconds (`PRIMECORTEX_WEB_TURN_TIMEOUT_SECS`, default 24 h).
#[must_use]
pub fn web_turn_timeout_secs() -> u64 {
    std::env::var("PRIMECORTEX_WEB_TURN_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(TURN_TIMEOUT_SECS)
}

/// Idle window for the web turn watchdog in seconds
/// (`PRIMECORTEX_WEB_TURN_IDLE_SECS`, default 600; `0` disables).
#[must_use]
pub fn web_turn_idle_secs() -> u64 {
    std::env::var("PRIMECORTEX_WEB_TURN_IDLE_SECS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(TURN_IDLE_SECS)
}

/// Env var for the delegation depth cap (`1..=8`, default 1).
pub const WEB_DELEGATION_DEPTH_ENV: &str = "PRIMECORTEX_WEB_DELEGATION_DEPTH";

/// Delegation depth from env (clamped 1..=8; default 1).
#[must_use]
pub fn delegation_depth_from_env() -> u8 {
    let parsed = std::env::var(WEB_DELEGATION_DEPTH_ENV)
        .ok()
        .and_then(|v| v.trim().parse::<u8>().ok())
        .unwrap_or(primecortex_orchestrate::DEFAULT_DELEGATION_DEPTH);
    primecortex_orchestrate::DelegationContext::clamp_depth(parsed)
}

// ---------------------------------------------------------------------------
// Remote control (local variant, wave 6.6): paired devices over SSE
// ---------------------------------------------------------------------------

/// One paired remote device (second tab / phone on loopback).
/// Pairing is by a one-time code shown in the primary browser;
/// the device then holds a long-lived credential that can be
/// revoked server-side. There is no cloud and no discovery:
/// everything is loopback/token.
#[derive(Debug, Clone)]
pub struct RemoteDevice {
    /// Stable device id.
    pub id: String,
    /// Human label (user-supplied at pairing, defaulted).
    pub label: String,
    /// Long-lived device credential (shown once at pairing).
    pub credential: String,
    /// Unix seconds when paired.
    pub paired_at: i64,
    /// Whether this device may send steer messages (paired = true;
    /// the primary browser session is always allowed).
    pub can_steer: bool,
}

/// Registry of paired devices + live SSE subscribers per session.
#[derive(Default)]
pub struct RemoteHub {
    pub(crate) devices: Mutex<HashMap<String, RemoteDevice>>,
    /// Live transcript subscribers: session id -> sender clones.
    pub(crate) subscribers: Mutex<HashMap<SessionId, Vec<mpsc::Sender<TurnUiEvent>>>>,
    /// Steer inbox per session: messages queued for the running
    /// turn (consumed at the next step boundary by the runner
    /// wrapper; when no turn runs they persist as the next prompt).
    pub(crate) steer_inbox: Mutex<HashMap<SessionId, Vec<SteerMessage>>>,
    /// Active mid-turn steering queues per running session.
    pub(crate) live_queues:
        Mutex<HashMap<SessionId, Arc<std::sync::Mutex<std::collections::VecDeque<String>>>>>,
    /// Active cancellation tokens per running session (for `POST /api/sessions/{id}/cancel`).
    pub(crate) cancel_tokens: Mutex<HashMap<SessionId, tokio_util::sync::CancellationToken>>,
}

/// One steer message from a paired device (or the primary tab).
#[derive(Debug, Clone)]
pub struct SteerMessage {
    /// Sending device label (or `browser` for the primary tab).
    pub from: String,
    /// Message text.
    pub text: String,
    /// Unix seconds when sent.
    pub at: i64,
}

impl RemoteHub {
    /// New empty hub.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Generate a fresh one-time pairing code (10 chars from a
    /// 32-symbol unambiguous alphabet via the OS CSPRNG; shown in
    /// the primary browser, entered once on the second device).
    /// Expires after 5 minutes and is invalidated after 5 wrong
    /// tries (enforced by the pairing handler).
    #[must_use]
    pub fn new_pairing_code() -> String {
        use ring::rand::{SecureRandom, SystemRandom};
        const ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut buf = [0u8; 10];
        if SystemRandom::new().fill(&mut buf).is_err() {
            // CSPRNG failure fallback: UUID bits mapped onto the same
            // alphabet (still 10 chars, never the old 6-digit form).
            let u = uuid::Uuid::new_v4();
            for (i, b) in u.as_bytes().iter().take(10).enumerate() {
                buf[i] = *b;
            }
        }
        buf.iter()
            .map(|b| ALPHABET[usize::from(*b) % ALPHABET.len()] as char)
            .collect()
    }

    /// Pair a device with a one-time code. The caller (primary
    /// browser flow) must have shown the code first; this function
    /// only records the pairing once the code matches the pending
    /// code registered via [`Self::begin_pairing`].
    pub async fn pair(&self, pending_code: &str, label: Option<String>) -> Option<RemoteDevice> {
        // Code check happens in the handler (single pending code);
        // here we only mint the credential + record.
        let _ = pending_code;
        let device = RemoteDevice {
            id: format!("dev-{}", uuid::Uuid::new_v4()),
            label: label
                .filter(|l| !l.trim().is_empty())
                .unwrap_or_else(|| "remote device".to_owned()),
            credential: format!("pcdev-{}", uuid::Uuid::new_v4()),
            paired_at: chrono::Utc::now().timestamp(),
            can_steer: true,
        };
        self.devices
            .lock()
            .await
            .insert(device.id.clone(), device.clone());
        Some(device)
    }

    /// All paired devices (credentials redacted for listing).
    pub async fn list(&self) -> Vec<serde_json::Value> {
        let map = self.devices.lock().await;
        map.values()
            .map(|d| {
                serde_json::json!({
                    "id": d.id,
                    "label": d.label,
                    "paired_at": d.paired_at,
                    "can_steer": d.can_steer,
                    "credential": "[hidden — shown once at pairing]",
                })
            })
            .collect()
    }

    /// Revoke a device (credential stops working immediately).
    pub async fn revoke(&self, id: &str) -> bool {
        self.devices.lock().await.remove(id).is_some()
    }

    /// The live paired device for `credential`, if any. Compare
    /// with [`constant_time_eq`] — never a plain `==` scan (WEB-1).
    pub async fn device_for_credential(&self, credential: &str) -> Option<RemoteDevice> {
        let map = self.devices.lock().await;
        map.values()
            .find(|d| constant_time_eq(d.credential.as_bytes(), credential.as_bytes()))
            .cloned()
    }

    /// Whether `credential` belongs to a live paired device.
    pub async fn credential_valid(&self, credential: &str) -> bool {
        self.device_for_credential(credential).await.is_some()
    }

    /// Subscribe to live transcript events of one session.
    pub async fn subscribe(&self, session_id: SessionId, tx: mpsc::Sender<TurnUiEvent>) {
        self.subscribers
            .lock()
            .await
            .entry(session_id)
            .or_default()
            .push(tx);
    }

    /// Non-blocking fan-out for synchronous observer callbacks
    /// (called from the agent loop; never awaits): try_lock the
    /// subscriber map and try_send to each live channel.
    pub fn broadcast_blocking(&self, session_id: SessionId, event: TurnUiEvent) {
        if let Ok(mut map) = self.subscribers.try_lock()
            && let Some(senders) = map.get_mut(&session_id)
        {
            senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        }
    }

    /// Fan one event out to all live subscribers of a session
    /// (best-effort: full/dead channels are dropped).
    pub async fn broadcast(&self, session_id: SessionId, event: TurnUiEvent) {
        let mut map = self.subscribers.lock().await;
        if let Some(senders) = map.get_mut(&session_id) {
            senders.retain(|tx| tx.try_send(event.clone()).is_ok());
        }
    }

    /// Queue a steer message for a session.
    pub async fn queue_steer(&self, session_id: SessionId, msg: SteerMessage) {
        self.steer_inbox
            .lock()
            .await
            .entry(session_id)
            .or_default()
            .push(msg);
    }

    /// Drain queued steer messages for a session.
    pub async fn drain_steer(&self, session_id: SessionId) -> Vec<SteerMessage> {
        self.steer_inbox
            .lock()
            .await
            .remove(&session_id)
            .unwrap_or_default()
    }

    /// Register the active `steer_queue` of a running turn.
    pub async fn register_live_queue(
        &self,
        session_id: SessionId,
        q: Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    ) {
        self.live_queues.lock().await.insert(session_id, q);
    }

    /// Unregister the active `steer_queue` after a turn completes.
    pub async fn unregister_live_queue(&self, session_id: SessionId) {
        self.live_queues.lock().await.remove(&session_id);
        self.cancel_tokens.lock().await.remove(&session_id);
    }

    /// Register a cancellation token for a running turn.
    pub async fn register_cancel(
        &self,
        session_id: SessionId,
        token: tokio_util::sync::CancellationToken,
    ) {
        self.cancel_tokens.lock().await.insert(session_id, token);
    }

    /// Cancel an active turn for `session_id` if running.
    pub async fn cancel_turn(&self, session_id: SessionId) -> bool {
        if let Some(tok) = self.cancel_tokens.lock().await.get(&session_id).cloned() {
            tok.cancel();
            return true;
        }
        false
    }

    /// Inject a steering message directly into the running turn if active.
    pub async fn push_live_steer(&self, session_id: SessionId, text: &str) -> bool {
        let q_opt = self.live_queues.lock().await.get(&session_id).cloned();
        if let Some(q) = q_opt
            && let Ok(mut guard) = q.lock()
        {
            guard.push_back(text.to_owned());
            return true;
        }
        false
    }

    /// Pending pairing code cell (one at a time, handler-owned via
    /// [`WebState::pending_pairing_code`]).
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }
}

// ---------------------------------------------------------------------------
// Turn runner seam
// ---------------------------------------------------------------------------

/// Attachment descriptor passed from the Web UI into a chat turn.
#[derive(Debug, Clone, Deserialize, serde::Serialize)]
pub struct WebAttachmentInput {
    #[serde(default)]
    pub id: Option<String>,
    pub filename: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub data_base64: Option<String>,
}

// ---------------------------------------------------------------------------
// Server state + router
// ---------------------------------------------------------------------------

/// Pending one-time pairing code (5 min expiry, invalidated after
/// 5 wrong tries by the pairing handler).
#[derive(Debug, Clone)]
pub struct PendingPairingCode {
    /// The code shown in the primary browser.
    pub code: String,
    /// Expiry instant (5 minutes after issue).
    pub expires_at: std::time::Instant,
    /// Wrong-code attempts so far.
    pub attempts: u8,
}

/// Max concurrent stateless (OpenAI-compat / A2A) turns (WEB-6).
pub(crate) const STATELESS_TURN_LIMIT: usize = 4;

/// Shared server state.
pub struct WebState {
    /// Session store (list/load/create/delete + turn persistence).
    pub store: Arc<SessionStore>,
    /// Turn runner (real agent in production, fake in tests).
    pub runner: Arc<dyn TurnRunner>,
    /// Provider slug/model for new sessions + `/v1/models`.
    pub provider_slug: String,
    /// Default model id for new sessions + `/v1/models`.
    pub model: String,
    /// Optional bearer token (`PRIMECORTEX_WEB_TOKEN`).
    pub token: Option<String>,
    /// Workspace cwd the agent tools run in.
    pub cwd: String,
    /// In-flight approval responders, per approval id.
    pub approvals: Arc<ApprovalHub>,
    /// The desktop-control app gate (one per server: the live
    /// engine, `computer.use` and the bar's questions share it).
    pub app_gate: Arc<super::app_gate::Gate>,
    /// Per-session turn locks (one turn per session at a time).
    pub(crate) locks: Mutex<HashMap<SessionId, Arc<Mutex<()>>>>,
    /// Delegation registry (task cards + background counter).
    pub delegations: Arc<DelegationHub>,
    /// Personal-assistant store (`assistants.json` in the data dir).
    pub assistants: Arc<AssistantStore>,
    /// Configured delegation depth cap (1..=8).
    pub delegation_depth: u8,
    /// Self provider for in-process delegation turns.
    pub provider: Option<Arc<dyn Provider>>,
    /// Tool registry for in-process delegation turns.
    pub tools: Option<Arc<ToolRegistry>>,
    /// Agent config for in-process delegation turns.
    pub agent_cfg: primecortex_core::AgentConfig,
    /// Sessions with a turn currently running (background counter).
    pub running_turns: Arc<Mutex<std::collections::HashSet<SessionId>>>,
    /// Detached live turn streams keyed by session id (close-window persistence & live re-attach).
    pub live_turns: Arc<Mutex<HashMap<SessionId, Arc<LiveTurnStream>>>>,
    /// Proactive agent inbox ("Dot"-style autonomous notifications).
    pub inbox: Arc<primecortex_orchestrate::InboxStore>,
    /// Multi-container Team Knowledge Base & Peer/Hub sync store.
    pub team_sync: Option<Arc<primecortex_vault::TeamSyncStore>>,
    /// Active OAuth 2.0 + PKCE login flows for native SaaS/Enterprise plugins.
    pub plugin_oauth: Arc<primecortex_tools::OAuthFlowStore>,
    /// Remote-control hub (paired devices, SSE subscribers, steer).
    pub remote: Arc<RemoteHub>,
    /// Pending one-time pairing code shown in the primary browser
    /// (single-use; replaced on each `POST /api/remote/pair/start`).
    pub pending_pairing_code: Arc<Mutex<Option<PendingPairingCode>>>,
    /// Named multi-bot teams (`teams.json`).
    pub teams: Arc<TeamStore>,
    /// Event-driven routines & scheduled digests (`routines.json`).
    pub routines: Arc<RoutineStore>,
    /// Optional data directory for plugin discovery (`<data_dir>/plugins`).
    pub data_dir: Option<std::path::PathBuf>,
    /// Optional memory store for `/api/memory`.
    pub memory: Option<Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>>,
    /// Reading of old chats (`/api/memory/learn`).
    pub catch_up: Arc<std::sync::Mutex<super::learning::CatchUp>>,
    /// Optional skills root directory (`<data_dir>/skills`) for `/api/skills`.
    pub skills_dir: Option<std::path::PathBuf>,
    /// Optional cron job registry (`schedule.json`) for `/api/schedules`.
    pub schedules: Option<Arc<primecortex_orchestrate::JobRegistry>>,
    /// Live recursive subagent manager (`/api/subagents`).
    pub subagents: Arc<primecortex_core::SubagentManager>,
    /// Google A2A JSON-RPC server (`/.well-known/agent.json`, `POST /a2a`).
    pub a2a: Arc<primecortex_a2a::A2aServer>,
    /// Pending OAuth PKCE sessions keyed by provider slug.
    pub pending_oauth: Arc<Mutex<HashMap<String, primecortex_provider::oauth::PkceSession>>>,
    /// Single-use short-lived tickets authorizing WebSocket upgrades
    /// (scoped per surface: terminal/browser/live; minted behind the
    /// auth gate via `POST /api/ws-ticket` or `/api/live/ticket`).
    pub ws_tickets: Arc<Mutex<HashMap<String, super::ratelimit::WsTicket>>>,
    /// Bind address the server was started on (Host allowlist input).
    pub bind_addr: Option<SocketAddr>,
    /// Per-IP rate limiter for remote pairing completion attempts.
    pub pair_limiter: Arc<super::ratelimit::IpRateLimiter>,
    /// Operator allowance for privileged step-up actions
    /// (`PRIMECORTEX_ALLOW_FULL_AUTO=1` baked in by the builder, or
    /// set in tests). Production with no auth method configured
    /// never satisfies step-up through this flag alone.
    pub allow_privileged: bool,
    /// Key of the desktop app's own window (`PRIMECORTEX_DESKTOP_OWNER_KEY`).
    pub owner_key: Option<String>,
    /// Opt-in proactive always-on agent store (default disabled = 0 solo cost).
    pub proactive: Arc<primecortex_orchestrate::ProactiveStore>,
    /// Persistent multi-day open loops & `L0..L3` autonomy tiers.
    pub open_loops: Arc<primecortex_orchestrate::OpenLoopStore>,
    /// Persistent idempotency ledger & Dead-Letter Queue for external actions.
    pub action_ledger: Arc<primecortex_orchestrate::ActionLedger>,
    /// Persistent contacts, preferred channels & urgency escalation policy.
    pub contacts: Arc<primecortex_orchestrate::ContactStore>,
    /// Shared hierarchical team task queue (claim/lock/retry/artifact refs).
    pub task_queue: Arc<primecortex_orchestrate::TaskQueue>,
    /// Append-only versioned prompt/policy/workflow store.
    pub versions: Arc<primecortex_orchestrate::VersionStore>,
    /// Ticker spawn guard: `true` once the single proactive ticker
    /// task exists. Spawned by `proactive_api::ensure_proactive_ticker`
    /// from `router::serve` (server start) and re-checked on
    /// proactive API calls so enabling in the UI starts it without
    /// a restart (the builder chain has no `Arc<Self>` yet).
    pub(crate) proactive_ticker_started: std::sync::atomic::AtomicBool,
    /// Opt-in Web Auth manager (HttpOnly session cookies, PBKDF2 password, OIDC/SSO, trusted proxy).
    pub auth: Arc<auth::AuthManager>,
    /// Concurrency bound for stateless turns (OpenAI-compat/A2A):
    /// at most [`STATELESS_TURN_LIMIT`] run at once (WEB-6).
    pub(crate) stateless_turn_semaphore: Arc<tokio::sync::Semaphore>,
}

impl WebState {
    /// Build state from parts (token resolved from env by caller).
    #[must_use]
    pub fn new(
        store: Arc<SessionStore>,
        runner: Arc<dyn TurnRunner>,
        provider_slug: impl Into<String>,
        model: impl Into<String>,
        token: Option<String>,
        cwd: impl Into<String>,
    ) -> Self {
        Self {
            store,
            runner,
            provider_slug: provider_slug.into(),
            model: model.into(),
            token,
            cwd: cwd.into(),
            approvals: Arc::new(ApprovalHub::default()),
            app_gate: Arc::new(super::app_gate::Gate::new(None)),
            locks: Mutex::new(HashMap::new()),
            delegations: Arc::new(DelegationHub::new()),
            assistants: Arc::new(AssistantStore::in_memory()),
            delegation_depth: primecortex_orchestrate::DEFAULT_DELEGATION_DEPTH,
            provider: None,
            tools: None,
            agent_cfg: primecortex_core::AgentConfig::default(),
            running_turns: Arc::new(Mutex::new(std::collections::HashSet::new())),
            live_turns: Arc::new(Mutex::new(HashMap::new())),
            inbox: Arc::new(primecortex_orchestrate::InboxStore::in_memory()),
            team_sync: None,
            plugin_oauth: Arc::new(primecortex_tools::OAuthFlowStore::new()),
            remote: Arc::new(RemoteHub::new()),
            pending_pairing_code: Arc::new(Mutex::new(None)),
            teams: Arc::new(TeamStore::in_memory()),
            routines: Arc::new(RoutineStore::in_memory()),
            data_dir: None,
            memory: None,
            catch_up: Arc::default(),
            skills_dir: None,
            schedules: None,
            subagents: primecortex_core::SubagentManager::new(),
            a2a: Arc::new(primecortex_a2a::A2aServer::new()),
            pending_oauth: Arc::new(Mutex::new(HashMap::new())),
            ws_tickets: Arc::new(Mutex::new(HashMap::new())),
            bind_addr: None,
            pair_limiter: Arc::new(super::ratelimit::IpRateLimiter::new()),
            allow_privileged: std::env::var("PRIMECORTEX_ALLOW_FULL_AUTO").as_deref() == Ok("1"),
            owner_key: std::env::var(super::gate::OWNER_KEY_ENV).ok(),
            proactive: Arc::new(primecortex_orchestrate::ProactiveStore::in_memory()),
            open_loops: Arc::new(primecortex_orchestrate::OpenLoopStore::in_memory()),
            action_ledger: Arc::new(primecortex_orchestrate::ActionLedger::in_memory()),
            contacts: Arc::new(primecortex_orchestrate::ContactStore::in_memory()),
            task_queue: Arc::new(primecortex_orchestrate::TaskQueue::in_memory()),
            versions: Arc::new(primecortex_orchestrate::VersionStore::in_memory()),
            proactive_ticker_started: std::sync::atomic::AtomicBool::new(false),
            auth: Arc::new(auth::AuthManager::disabled()),
            stateless_turn_semaphore: Arc::new(tokio::sync::Semaphore::new(STATELESS_TURN_LIMIT)),
        }
    }

    /// Attach an [`auth::AuthManager`] (e.g. `AuthManager::from_env()` in production).
    #[must_use]
    pub fn with_auth(mut self, auth: Arc<auth::AuthManager>) -> Self {
        self.auth = auth;
        self
    }

    /// Allow privileged step-up actions without re-authentication
    /// (test/operator opt-in; see `allow_privileged`).
    #[must_use]
    pub fn with_allow_privileged(mut self, allow: bool) -> Self {
        self.allow_privileged = allow;
        self
    }

    /// Record the bind address (Host allowlist input).
    #[must_use]
    pub fn with_bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind_addr = Some(addr);
        self
    }

    /// Share the same [`primecortex_core::SubagentManager`] used by the turn runner.
    #[must_use]
    pub fn with_subagents_manager(
        mut self,
        subagents: Arc<primecortex_core::SubagentManager>,
    ) -> Self {
        self.subagents = subagents;
        self
    }

    /// Share the desktop-control app gate with the turn runner
    /// (one gate per server; the bar's answers reach both engines).
    #[must_use]
    pub fn with_app_gate(mut self, gate: Arc<super::app_gate::Gate>) -> Self {
        self.app_gate = gate;
        self
    }

    /// Attach a persistent bot-team store.
    #[must_use]
    pub fn with_teams(mut self, teams: Arc<TeamStore>) -> Self {
        self.teams = teams;
        self
    }

    /// Attach a persistent routine/webhook store.
    #[must_use]
    pub fn with_routines(mut self, routines: Arc<RoutineStore>) -> Self {
        self.routines = routines;
        self
    }

    /// Attach the data directory (enables plugin discovery & persisted approval mode).
    #[must_use]
    pub fn with_data_dir(mut self, data_dir: std::path::PathBuf) -> Self {
        if let Ok(raw) = std::fs::read_to_string(data_dir.join("approval-mode.txt")) {
            let saved = ApprovalMode::from_str_lossy(&raw);
            self.approvals.set_mode(saved);
        }
        // T17A: remembered ("always allow this exact call")
        // approval answers save exact-args rules into this dir.
        self.approvals.set_remember_dir(data_dir.clone());
        // Browser history/permissions store (rows B1-B12) + the
        // permission asker bridge onto this hub.
        primecortex_tools::init_browser_data_dir(&data_dir);
        super::routes::browser_data::install_permission_asker(Arc::clone(&self.approvals));
        if let Ok(pstore) = primecortex_orchestrate::ProactiveStore::open(&data_dir) {
            self.proactive = Arc::new(pstore);
        }
        if let Ok(lstore) = primecortex_orchestrate::OpenLoopStore::open(&data_dir) {
            self.open_loops = Arc::new(lstore);
        }
        if let Ok(ledger) = primecortex_orchestrate::ActionLedger::open(&data_dir) {
            self.action_ledger = Arc::new(ledger);
        }
        if let Ok(cstore) = primecortex_orchestrate::ContactStore::open(&data_dir) {
            self.contacts = Arc::new(cstore);
        }
        if let Ok(tq) = primecortex_orchestrate::TaskQueue::open(&data_dir) {
            self.task_queue = Arc::new(tq);
        }
        if let Ok(vs) = primecortex_orchestrate::VersionStore::open(&data_dir) {
            self.versions = Arc::new(vs);
        }
        // The app gate reads its saved always-allowed apps from the
        // same dir.
        if !self.app_gate.has_data_dir() {
            self.app_gate = Arc::new(super::app_gate::Gate::new(Some(data_dir.clone())));
        }
        self.data_dir = Some(data_dir);
        self
    }

    /// Attach the memory store for `/api/memory`.
    #[must_use]
    pub fn with_memory(
        mut self,
        memory: Arc<std::sync::Mutex<primecortex_memory::MemoryStore>>,
    ) -> Self {
        self.memory = Some(memory);
        self
    }

    /// Attach the skills directory for `/api/skills`.
    #[must_use]
    pub fn with_skills_dir(mut self, skills_dir: std::path::PathBuf) -> Self {
        self.skills_dir = Some(skills_dir);
        self
    }

    /// Attach a persistent proactive inbox store for `/api/inbox`.
    #[must_use]
    pub fn with_inbox(mut self, inbox: Arc<primecortex_orchestrate::InboxStore>) -> Self {
        self.inbox = inbox;
        self
    }

    /// Attach a shared team knowledge sync store for `/api/team/*`.
    #[must_use]
    pub fn with_team_sync(mut self, team_sync: Arc<primecortex_vault::TeamSyncStore>) -> Self {
        self.team_sync = Some(team_sync);
        self
    }

    /// Attach the cron job registry for `/api/schedules`.
    #[must_use]
    pub fn with_schedules(mut self, schedules: Arc<primecortex_orchestrate::JobRegistry>) -> Self {
        self.schedules = Some(schedules);
        self
    }

    /// Attach the self runtime for in-process delegation (CLI wiring;
    /// tests use [`WebState::new`] + [`AgentTurnRunner`] directly).
    #[must_use]
    pub fn with_delegation_runtime(
        mut self,
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        cfg: primecortex_core::AgentConfig,
    ) -> Self {
        self.provider = Some(provider);
        self.tools = Some(tools);
        self.agent_cfg = cfg;
        self
    }

    /// Attach a persistent assistant store (data-dir backed).
    #[must_use]
    pub fn with_assistants(mut self, store: Arc<AssistantStore>) -> Self {
        self.assistants = store;
        self
    }

    /// Share a [`RemoteHub`] with the turn runner (CLI wiring:
    /// one hub serves observer fan-out + device routes).
    #[must_use]
    pub fn with_remote_hub(mut self, hub: Arc<RemoteHub>) -> Self {
        self.remote = hub;
        self
    }

    /// Set the delegation depth cap (clamped 1..=8).
    #[must_use]
    pub fn with_delegation_depth(mut self, depth: u8) -> Self {
        self.delegation_depth = primecortex_orchestrate::DelegationContext::clamp_depth(depth);
        self
    }

    /// Background-work snapshot for the UI counter: running
    /// delegations + sessions with a turn in flight.
    pub async fn background_counts(&self) -> (usize, usize) {
        let delegations = self.delegations.running_count().await;
        let turns = self.running_turns.lock().await.len();
        (delegations, turns)
    }

    pub(crate) async fn turn_lock(&self, id: SessionId) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().await;
        map.entry(id)
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}
