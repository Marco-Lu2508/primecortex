//! Browser data API (rows B1–B4): history search/reopen/delete,
//! clear-by-range, download folder, agent permissions, developer
//! mode, and the sign-in pause. Plus the permission asker bridge
//! that turns tool-side questions into the chat's approval flow.
//!
//! The asker parks on the same `ApprovalHub` as tool approvals, so
//! the person answers in the same card UI (`approvals.js`); the
//! wire answer (`once`/`site`/`all`/`decline`) is applied by the
//! tools-side `check_slot`. A web page or the model can never call
//! these handlers to grant themselves anything: every mutating
//! route writes only the store fields the person picked here.

use super::*;
use std::sync::Arc;

fn store(state: &WebState) -> Option<primecortex_tools::BrowserDataStore> {
    state
        .data_dir
        .as_deref()
        .map(primecortex_tools::BrowserDataStore::open)
        .or_else(primecortex_tools::shared_browser_store)
}

/// Time-range keys for clear: `hour`, `day`, `week`, `month`, `all`.
fn cutoff_ms(range: &str, now_ms: u64) -> u64 {
    let span = match range {
        "hour" => 3_600_000,
        "day" => 86_400_000,
        "week" => 7 * 86_400_000,
        "month" => 30 * 86_400_000,
        _ => 0,
    };
    if span == 0 {
        0
    } else {
        now_ms.saturating_sub(span)
    }
}

#[derive(Deserialize)]
pub(crate) struct HistoryQuery {
    #[serde(default)]
    pub(crate) q: Option<String>,
    #[serde(default)]
    pub(crate) limit: Option<usize>,
}

/// `GET /api/browser/history?q=&limit=` — suggestions/search.
pub(crate) async fn history_handler(
    State(state): State<Arc<WebState>>,
    axum::extract::Query(query): axum::extract::Query<HistoryQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Ok(Json(
            serde_json::json!({ "entries": [], "available": false }),
        ));
    };
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let snap = store.snapshot();
    let entries: Vec<serde_json::Value> = snap
        .search_history(query.q.as_deref().unwrap_or(""), limit)
        .iter()
        .map(|e| serde_json::json!({ "url": e.url, "title": e.title, "ts_ms": e.ts_ms }))
        .collect();
    Ok(Json(
        serde_json::json!({ "entries": entries, "available": true }),
    ))
}

#[derive(Deserialize)]
pub(crate) struct HistoryDeleteBody {
    pub(crate) url: String,
}

/// `POST /api/browser/history/delete` — remove one entry.
pub(crate) async fn history_delete_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<HistoryDeleteBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    let removed = store.update(|d| d.delete_entry(&body.url));
    Ok(Json(serde_json::json!({ "removed": removed })))
}

#[derive(Deserialize)]
pub(crate) struct HistoryClearBody {
    /// `hour` | `day` | `week` | `month` | `all`.
    #[serde(default = "default_range")]
    pub(crate) range: String,
    /// Data kinds: `history` only today (cookies/cache live in the
    /// profile; see docs/BROWSER.md for the native clear path).
    #[serde(default)]
    pub(crate) kinds: Vec<String>,
}

fn default_range() -> String {
    "all".to_owned()
}

/// `POST /api/browser/history/clear` — clear by time range.
pub(crate) async fn history_clear_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<HistoryClearBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    let now = primecortex_tools::builtins::browser_data::now_ms();
    let before = cutoff_ms(&body.range, now);
    let kinds = body.kinds.clone();
    let cleared = store.update(|d| {
        // Only `history` is cleared here; cookies/cache/passwords
        // live in the browser profile and are cleared by the native
        // shell (ClearBrowsingDataInTimeRange) or not at all on
        // web/headless — reported honestly in the reply.
        if kinds.is_empty() || kinds.iter().any(|k| k == "history") {
            d.clear_history_before(before)
        } else {
            0
        }
    });
    Ok(Json(
        serde_json::json!({ "cleared": cleared, "range": body.range }),
    ))
}

/// `GET /api/browser/data` — the whole settings view.
pub(crate) async fn browser_data_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Ok(Json(serde_json::json!({ "available": false })));
    };
    let snap = store.snapshot();
    Ok(Json(serde_json::json!({
        "available": true,
        "permissions": snap.permissions.to_json(),
        "download_dir": snap.download_dir,
        "ask_download_dir": snap.ask_download_dir,
        "developer_mode": snap.developer_mode,
        "signin_paused": snap.signin_paused,
        "history_count": snap.history.len(),
        "system_downloads_dir": primecortex_tools::system_downloads_dir().to_string_lossy(),
    })))
}

#[derive(Deserialize)]
pub(crate) struct BrowserSettingsBody {
    #[serde(default)]
    pub(crate) browse: Option<String>,
    #[serde(default)]
    pub(crate) download: Option<String>,
    #[serde(default)]
    pub(crate) upload: Option<String>,
    #[serde(default)]
    pub(crate) download_dir: Option<String>,
    #[serde(default)]
    pub(crate) ask_download_dir: Option<bool>,
    #[serde(default)]
    pub(crate) developer_mode: Option<bool>,
}

/// `POST /api/browser/settings` — defaults + download folder +
/// developer mode. Requires the desktop owner key or step-up
/// (privileged route), like other settings writes.
pub(crate) async fn browser_settings_handler(
    State(state): State<Arc<WebState>>,
    headers: axum::http::HeaderMap,
    peer: PeerAddr,
    Json(body): Json<BrowserSettingsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !super::step_up_satisfied(&state, &headers, peer.0).await {
        return Err(super::step_up_required(
            "changing browser agent permissions",
        ));
    }
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    store.update(|d| {
        if let Some(v) = &body.browse {
            d.permissions.set_default("browse", v);
        }
        if let Some(v) = &body.download {
            d.permissions.set_default("download", v);
        }
        if let Some(v) = &body.upload {
            d.permissions.set_default("upload", v);
        }
        if let Some(v) = &body.download_dir {
            d.download_dir = v.trim().to_owned();
        }
        if let Some(v) = body.ask_download_dir {
            d.ask_download_dir = v;
        }
        if let Some(v) = body.developer_mode {
            d.developer_mode = v;
        }
    });
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct SitePermBody {
    pub(crate) host: String,
    #[serde(default)]
    pub(crate) remove: bool,
    #[serde(default)]
    pub(crate) browse: Option<String>,
    #[serde(default)]
    pub(crate) download: Option<String>,
    #[serde(default)]
    pub(crate) upload: Option<String>,
    #[serde(default)]
    pub(crate) cdp: Option<String>,
}

/// `POST /api/browser/permissions/site` — per-site exception
/// (step-up gated like the defaults).
pub(crate) async fn browser_site_perm_handler(
    State(state): State<Arc<WebState>>,
    headers: axum::http::HeaderMap,
    peer: PeerAddr,
    Json(body): Json<SitePermBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if !super::step_up_satisfied(&state, &headers, peer.0).await {
        return Err(super::step_up_required(
            "changing per-site browser permissions",
        ));
    }
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    store.update(|d| {
        if body.remove {
            d.permissions.remove_site(&body.host);
            return;
        }
        if let Some(v) = &body.browse {
            d.permissions.set_site_slot(&body.host, "browse", v);
        }
        if let Some(v) = &body.download {
            d.permissions.set_site_slot(&body.host, "download", v);
        }
        if let Some(v) = &body.upload {
            d.permissions.set_site_slot(&body.host, "upload", v);
        }
        if let Some(v) = &body.cdp {
            d.permissions.set_site_slot(&body.host, "cdp", v);
        }
    });
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct SigninBody {
    pub(crate) host: String,
    pub(crate) paused: bool,
}

/// `POST /api/browser/signin` — pause/resume sign-in for a host
/// ("I'm done" clears the pause).
pub(crate) async fn browser_signin_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SigninBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    store.set_signin_paused(&body.host, body.paused);
    Ok(Json(
        serde_json::json!({ "ok": true, "paused": body.paused, "host": body.host }),
    ))
}

/// Install the permission asker: parks on the shared hub's
/// permission channel; the UI polls `pending_perms` and answers
/// via `POST /api/sessions/:id/approve` with `browser_answer`.
pub fn install_permission_asker(hub: Arc<crate::web::gate::ApprovalHub>) {
    use primecortex_tools::builtins::browser_perm::{PermQuestion, PermissionAsker};
    let asker: PermissionAsker = Arc::new(move |q: PermQuestion| {
        let hub = Arc::clone(&hub);
        Box::pin(async move { ask_via_hub(&hub, q).await })
    });
    primecortex_tools::builtins::browser_perm::set_permission_asker(Some(asker));
}

async fn ask_via_hub(
    hub: &crate::web::gate::ApprovalHub,
    q: primecortex_tools::builtins::browser_perm::PermQuestion,
) -> String {
    use primecortex_tools::builtins::browser_perm::answer;
    // Full access switched on while the turn was already running.
    if hub.mode() == crate::web::gate::ApprovalMode::FullAuto
        && matches!(q.slot.as_str(), "browse" | "download" | "upload")
    {
        return answer::ONCE.to_owned();
    }
    let arguments = serde_json::json!({
        "browser_permission": {
            "slot": q.slot,
            "host": q.host,
            "label": q.label,
        },
    });
    let (_id, rx) = hub.register_perm(&q.session_id, arguments);
    rx.await.unwrap_or_else(|_| answer::UNANSWERED.to_owned())
}

/// `GET /api/browser/permissions/pending` — parked permission
/// asks for the current chat (the UI renders the four buttons).
pub(crate) async fn browser_perm_pending_handler(
    State(state): State<Arc<WebState>>,
    axum::extract::Query(query): axum::extract::Query<PermPendingQuery>,
) -> Json<serde_json::Value> {
    let all = state.approvals.pending_perms();
    let items: Vec<serde_json::Value> = match &query.session {
        Some(sid) => all
            .into_iter()
            .filter(|v| v["session_id"] == sid.as_str())
            .collect(),
        None => all,
    };
    Json(serde_json::json!({ "pending": items }))
}

#[derive(Deserialize)]
pub(crate) struct PermPendingQuery {
    #[serde(default)]
    pub(crate) session: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct HistoryRecordBody {
    pub(crate) url: String,
    #[serde(default)]
    pub(crate) title: String,
}

/// `POST /api/browser/history/record` — the shell reports the
/// person's own visit (user-profile tabs only; enforced shell-side).
pub(crate) async fn history_record_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<HistoryRecordBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(store) = store(&state) else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "no browser data dir",
        ));
    };
    store.record_history(&body.url, &body.title);
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[derive(Deserialize)]
pub(crate) struct SiteToolsQuery {
    pub(crate) id: String,
}

/// `GET /api/browser/site-tools?id=` — list the page's WebMCP tools.
pub(crate) async fn site_tools_list_handler(
    axum::extract::Query(query): axum::extract::Query<SiteToolsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match primecortex_tools::web_browser_site_tools(&query.id).await {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e.to_string())),
    }
}

#[derive(Deserialize)]
pub(crate) struct SiteToolCallHttpBody {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) arguments: serde_json::Value,
}

/// `POST /api/browser/site-tools/call` — call one site tool.
pub(crate) async fn site_tool_call_handler(
    Json(body): Json<SiteToolCallHttpBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match primecortex_tools::web_browser_site_tool_call(&body.id, &body.name, &body.arguments).await
    {
        Ok(v) => Ok(Json(v)),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e.to_string())),
    }
}

#[derive(Deserialize)]
pub(crate) struct TakeoverBody {
    pub(crate) id: String,
    pub(crate) on: bool,
}

/// `POST /api/browser/takeover` — the person drives the browser and the
/// chat's agent has to wait, or gives it back. `id` is the chat.
pub(crate) async fn browser_takeover_handler(
    Json(body): Json<TakeoverBody>,
) -> Json<serde_json::Value> {
    primecortex_tools::set_browser_takeover(&body.id, body.on);
    Json(serde_json::json!({ "ok": true, "on": body.on }))
}

#[derive(Deserialize)]
pub(crate) struct AnnotateBody {
    pub(crate) id: String,
    /// Texts of the editor in the language of the UI.
    #[serde(default)]
    pub(crate) labels: serde_json::Value,
}

/// `POST /api/browser/annotate` — open or close the annotation editor in
/// the page of a browser session. The desktop app runs the same script
/// in its own tabs.
pub(crate) async fn browser_annotate_handler(
    Json(body): Json<AnnotateBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_annotate_toggle(&body.id, &body.labels)
        .await
        .map(Json)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))
}

/// `GET /api/browser/annotate?id=` — whether the editor is still open,
/// and the annotation once it is saved.
pub(crate) async fn browser_annotate_result_handler(
    axum::extract::Query(query): axum::extract::Query<SiteToolsQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    primecortex_tools::web_browser_annotate_result(&query.id)
        .await
        .map(Json)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))
}

/// `GET /api/browser/annotate/script` — the editor for the desktop app.
pub(crate) async fn browser_annotate_script_handler() -> impl axum::response::IntoResponse {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; charset=utf-8",
        )],
        primecortex_tools::ANNOTATE_IN_PAGE_JS.trim(),
    )
}
