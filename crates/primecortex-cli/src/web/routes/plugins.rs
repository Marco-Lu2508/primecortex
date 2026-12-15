//! Plugin handlers: harness config, approval mode, native plugin
//! management + OAuth apps, GitHub device flow, and plugin testing.

use super::*;

/// Test connectivity for a configured enterprise native plugin (`POST /api/plugins/native/{id}/test`).
pub(crate) async fn test_native_plugin_handler(
    State(state): State<Arc<WebState>>,
    AxPath(plugin_id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = state
        .data_dir
        .clone()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "data_dir not configured"))?;
    match primecortex_tools::test_enterprise_plugin(&dir, &plugin_id).await {
        Ok(res) => Ok(Json(res)),
        Err(e) => Err(err_json(StatusCode::BAD_GATEWAY, &e.to_string())),
    }
}

pub(crate) async fn get_harness_config_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::HarnessConfig::load(&dir);
    Json(serde_json::json!({
        "config": cfg,
        "supported_languages": primecortex_tools::SUPPORTED_LANGUAGES,
        "supported_themes": primecortex_tools::SUPPORTED_THEMES,
    }))
}

#[derive(Deserialize)]
pub(crate) struct SetHarnessConfigReq {
    #[serde(default)]
    pub(crate) language: Option<String>,
    #[serde(default)]
    pub(crate) theme: Option<String>,
    #[serde(default)]
    pub(crate) custom_instructions: Option<String>,
    #[serde(default)]
    pub(crate) default_split_tab: Option<String>,
}

pub(crate) async fn set_harness_config_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<SetHarnessConfigReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::HarnessConfig::load(&dir);
    if let Some(l) = body.language {
        let low = l.trim().to_ascii_lowercase();
        if primecortex_tools::SUPPORTED_LANGUAGES.contains(&low.as_str()) {
            cfg.language = low;
        }
    }
    if let Some(t) = body.theme {
        let low = t.trim().to_ascii_lowercase();
        if primecortex_tools::SUPPORTED_THEMES.contains(&low.as_str()) {
            cfg.theme = low;
        }
    }
    if let Some(inst) = body.custom_instructions {
        cfg.custom_instructions = inst;
    }
    if let Some(tab) = body.default_split_tab {
        cfg.default_split_tab = tab.trim().to_ascii_lowercase();
    }
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "config": cfg })))
}

pub(crate) async fn get_approval_mode_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "mode": state.approvals.mode().as_str(),
    }))
}

#[derive(Deserialize)]
pub(crate) struct SetApprovalModeRequest {
    pub(crate) mode: String,
}

pub(crate) async fn set_approval_mode_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(body): Json<SetApprovalModeRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let parsed = ApprovalMode::from_str_lossy(&body.mode);
    let peer_ip = peer.0;
    // `full_auto` auto-approves every gated tool call from any
    // source: it requires a fresh step-up re-authentication (or the
    // operator env PRIMECORTEX_ALLOW_FULL_AUTO=1), is never granted
    // from the chat body, and never force-answers pending approvals.
    if parsed == ApprovalMode::FullAuto && !step_up_satisfied(&state, &headers, peer_ip).await {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "full_auto requires step-up authentication (POST /api/auth/step-up) or PRIMECORTEX_ALLOW_FULL_AUTO=1",
        ));
    }
    state.approvals.set_mode(parsed);
    if let Some(ref dir) = state.data_dir {
        let _ = std::fs::create_dir_all(dir);
        let _ = std::fs::write(dir.join("approval-mode.txt"), parsed.as_str());
    }
    let actor = current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or_else(|| "-".to_owned());
    super::security::audit_web_event(
        &state,
        &format!("approval_mode_{}", parsed.as_str()),
        &actor,
        "approval mode changed via API",
    );
    Ok(Json(serde_json::json!({
        "ok": true,
        "mode": parsed.as_str(),
    })))
}

pub(crate) async fn list_native_plugins_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let plugins = cfg.views_with_oauth(Some(&dir));
    let oauth_families = primecortex_tools::list_oauth_family_views(&dir);
    let enabled_count = plugins.iter().filter(|p| p.enabled).count();
    Json(serde_json::json!({
        "plugins": plugins,
        "oauth_families": oauth_families,
        "enabled_count": enabled_count,
    }))
}

pub(crate) async fn list_plugin_oauth_families_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let dir = web_data_dir(&state);
    Json(serde_json::json!({
        "families": primecortex_tools::list_oauth_family_views(&dir),
    }))
}

#[derive(Deserialize)]
pub(crate) struct SaveOAuthAppBody {
    pub(crate) client_id: String,
    #[serde(default)]
    pub(crate) client_secret: String,
    #[serde(default)]
    pub(crate) scopes: Option<String>,
}

pub(crate) async fn save_plugin_oauth_app_handler(
    State(state): State<Arc<WebState>>,
    AxPath(family): AxPath<String>,
    Json(body): Json<SaveOAuthAppBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(spec) = primecortex_tools::oauth_family_for(&family) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown OAuth provider family '{family}'"),
        ));
    };
    let cid = body.client_id.trim();
    if cid.is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "client_id is required"));
    }
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::OAuthAppsConfig::load(&dir);
    let existing = cfg.apps.get(spec.family).cloned().unwrap_or_default();
    let secret = if body.client_secret.trim().is_empty() {
        existing.client_secret
    } else {
        body.client_secret.trim().to_owned()
    };
    cfg.apps.insert(
        spec.family.to_owned(),
        primecortex_tools::OAuthAppCreds {
            client_id: cid.to_owned(),
            client_secret: secret,
            scopes: body.scopes.filter(|s| !s.trim().is_empty()),
            custom_authorize_url: existing.custom_authorize_url,
            custom_token_url: existing.custom_token_url,
        },
    );
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "family": spec.family,
        "display_name": spec.display_name,
    })))
}

#[derive(Deserialize, Default)]
pub(crate) struct StartOAuthBody {
    #[serde(default)]
    pub(crate) origin: Option<String>,
    #[serde(default = "default_true_oauth")]
    pub(crate) connect_family: bool,
}

pub(crate) fn default_true_oauth() -> bool {
    true
}

pub(crate) async fn start_plugin_oauth_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    headers: axum::http::HeaderMap,
    Json(body): Json<StartOAuthBody>,
) -> Result<Response, (StatusCode, Json<serde_json::Value>)> {
    let Some(spec) = primecortex_tools::oauth_family_for(&id) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("'{id}' does not support OAuth 2.0 login"),
        ));
    };
    let origin = body
        .origin
        .as_deref()
        .map(str::trim)
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
        .map(|s| s.trim_end_matches('/').to_owned())
        .unwrap_or_else(|| {
            let host = headers
                .get(header::HOST)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("127.0.0.1:8765");
            let proto = headers
                .get("x-forwarded-proto")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("http");
            format!("{proto}://{host}")
        });
    let redirect_uri = format!("{origin}/api/plugins/oauth/callback");
    let dir = web_data_dir(&state);

    let first_attempt =
        state
            .plugin_oauth
            .start_flow(&dir, &id, &redirect_uri, body.connect_family);

    let flow_res = match first_attempt {
        Err(ref e)
            if e.to_string().contains("OAUTH_APP_NOT_CONFIGURED:")
                && primecortex_tools::dcr_resource_url_for(spec.family).is_some() =>
        {
            // Zero-config OAuth 2.1 Dynamic Client Registration (RFC 9728 + RFC 8414 + RFC 7591)
            match primecortex_tools::try_dynamic_client_registration(&dir, spec, &redirect_uri)
                .await
            {
                Ok(_) => {
                    state
                        .plugin_oauth
                        .start_flow(&dir, &id, &redirect_uri, body.connect_family)
                }
                Err(_) => first_attempt,
            }
        }
        other => other,
    };

    match flow_res {
        Ok(res) => {
            // EXT-14 (login-CSRF binding): hand the per-flow binding token
            // to the starting browser only, as an httpOnly cookie scoped
            // to the OAuth routes; the callback must present it back.
            let secure = if origin.starts_with("https://") {
                "; Secure"
            } else {
                ""
            };
            let cookie = format!(
                "pc_oauth_binding={}; HttpOnly; SameSite=Lax; Path=/api/plugins/oauth; Max-Age=900{secure}",
                res.browser_binding
            );
            Ok((
                StatusCode::OK,
                [(header::SET_COOKIE, cookie)],
                Json(serde_json::json!({
                    "ok": true,
                    "auth_url": res.auth_url,
                    "family": res.family,
                    "display_name": res.display_name,
                    "redirect_uri": res.redirect_uri,
                    "target_plugins": res.target_plugins,
                })),
            )
                .into_response())
        }
        Err(e) if e.to_string().contains("OAUTH_APP_NOT_CONFIGURED:") => Err((
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "needs_app_config": true,
                "family": spec.family,
                "display_name": spec.display_name,
                "button_label": spec.button_label,
                "console_url": spec.console_url,
                "env_prefix": spec.env_prefix,
                "redirect_uri": redirect_uri,
                "plugin_ids": spec.plugin_ids,
                "error": format!("Einmalige OAuth-App-Konfiguration für {} erforderlich.", spec.display_name),
            })),
        )),
        Err(e) => Err(err_json(StatusCode::BAD_REQUEST, &e.to_string())),
    }
}

#[derive(Deserialize)]
pub(crate) struct OAuthCallbackQuery {
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) state: Option<String>,
    #[serde(default)]
    pub(crate) error: Option<String>,
    #[serde(default)]
    pub(crate) error_description: Option<String>,
}

/// Constant bootstrap script of the OAuth callback page: reads the
/// JSON data block and posts it to the opener at this origin. It
/// contains no interpolated data, so its sha256 hash is stable and
/// pinned in the response CSP (no `'unsafe-inline'` needed).
const OAUTH_CALLBACK_SCRIPT: &str = "try{var p=JSON.parse(document.getElementById('oauth-payload').textContent);if(window.opener){window.opener.postMessage(p,location.origin);}}catch(e){}setTimeout(()=>window.close(),1200);";

/// Escape a JSON document for embedding in a
/// `<script type="application/json">` block: `<`, `>`, `&`,
/// U+2028 and U+2029 become `\uXXXX` so no sequence can terminate
/// the element or the script string.
fn escape_json_for_script_block(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for ch in json.chars() {
        match ch {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            _ => out.push(ch),
        }
    }
    out
}

/// HTML-escape text for the callback page (element and attribute
/// contexts): `& < > " '` all become entities.
fn escape_html_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// base64 (standard alphabet, padded) of bytes — for CSP hashes.
fn base64_standard(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// CSP for the callback page: the only inline script is the
/// constant [`OAUTH_CALLBACK_SCRIPT`], pinned by hash.
fn oauth_callback_csp() -> String {
    use sha2::{Digest, Sha256};
    let hash = Sha256::digest(OAUTH_CALLBACK_SCRIPT.as_bytes());
    format!(
        "default-src 'none'; script-src 'sha256-{}'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'",
        base64_standard(&hash)
    )
}

pub(crate) async fn plugin_oauth_callback_handler(
    State(state): State<Arc<WebState>>,
    headers: HeaderMap,
    Query(q): Query<OAuthCallbackQuery>,
) -> Response {
    let dir = web_data_dir(&state);
    let outcome: Result<primecortex_tools::OAuthCompleteResult, String> = if let Some(err) = q.error
    {
        Err(format!(
            "{err}: {}",
            q.error_description.unwrap_or_default()
        ))
    } else if let (Some(st), Some(code)) = (q.state.as_deref(), q.code.as_deref()) {
        // EXT-14: the starting browser's binding cookie must be present;
        // a bare cross-site callback (login CSRF) carries no valid binding.
        let binding = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|cookies| {
                cookies
                    .split(';')
                    .find_map(|c| c.trim().strip_prefix("pc_oauth_binding=").map(str::trim))
            })
            .unwrap_or("");
        state
            .plugin_oauth
            .complete_callback(&dir, st, code, binding)
            .await
            .map_err(|e| e.to_string())
    } else {
        Err("Missing `code` or `state` query parameter in OAuth callback.".into())
    };

    let (title, msg, payload_json, ok) = match outcome {
        Ok(res) => {
            let cnt = res.connected_plugins.len();
            let payload = serde_json::json!({
                "type": "primecortex-oauth-done",
                "ok": true,
                "family": res.family,
                "display_name": res.display_name,
                "connected_plugins": res.connected_plugins,
                "has_refresh_token": res.has_refresh_token,
            });
            (
                format!("{} verbunden!", res.display_name),
                format!(
                    "{cnt} Plugin(s) erfolgreich per OAuth 2.0 verbunden{}. Dieses Fenster schließt sich automatisch.",
                    if res.has_refresh_token {
                        " (Auto-Refresh aktiv)"
                    } else {
                        ""
                    }
                ),
                payload.to_string(),
                true,
            )
        }
        Err(e) => {
            let payload = serde_json::json!({
                "type": "primecortex-oauth-done",
                "ok": false,
                "error": e,
            });
            (
                "OAuth-Anmeldung fehlgeschlagen".to_owned(),
                e,
                payload.to_string(),
                false,
            )
        }
    };
    let safe_title = escape_html_text(&title);
    let safe_msg = escape_html_text(&msg);
    let accent = if ok { "#3fb950" } else { "#f87171" };
    // Attacker-controlled error text lives ONLY inside the JSON
    // data block (script-context escaped); the bootstrap script
    // below is a constant with no interpolation.
    let payload_escaped = escape_json_for_script_block(&payload_json);
    let html = format!(
        r#"<!doctype html><html lang="de"><head><meta charset="utf-8"><title>{safe_title}</title>
<style>body{{margin:0;min-height:100vh;display:flex;align-items:center;justify-content:center;background:#0f0f11;color:#f2f2f5;font-family:Inter,system-ui,sans-serif;padding:24px;}}
.card{{max-width:440px;width:100%;background:#17171b;border:1px solid #2b2b33;border-radius:14px;padding:24px;text-align:center;box-shadow:0 20px 50px rgba(0,0,0,0.45);}}
.dot{{width:42px;height:42px;border-radius:999px;background:{accent}22;color:{accent};display:inline-flex;align-items:center;justify-content:center;font-size:20px;font-weight:700;margin-bottom:12px;}}
h1{{margin:0 0 8px;font-size:18px;}}p{{margin:0;color:#a1a1aa;font-size:13.5px;line-height:1.5;}}</style></head>
<body><div class="card"><div class="dot">{icon}</div><h1>{safe_title}</h1><p>{safe_msg}</p></div>
<script type="application/json" id="oauth-payload">{payload_escaped}</script>
<script>{script}</script></body></html>"#,
        icon = if ok { "✓" } else { "!" },
        script = OAUTH_CALLBACK_SCRIPT,
    );
    Response::builder()
        .status(if ok {
            StatusCode::OK
        } else {
            StatusCode::BAD_REQUEST
        })
        .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
        // The binding cookie is single-use: clear it on completion.
        .header(
            header::SET_COOKIE,
            "pc_oauth_binding=; HttpOnly; SameSite=Lax; Path=/api/plugins/oauth; Max-Age=0",
        )
        // This page's own CSP: hash-pinned constant script only, so
        // it stays valid when the global CSP drops 'unsafe-inline'.
        .header(
            header::HeaderName::from_static("content-security-policy"),
            header::HeaderValue::from_str(&oauth_callback_csp())
                .unwrap_or_else(|_| header::HeaderValue::from_static("default-src 'none'")),
        )
        .body(Body::from(html))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[derive(Deserialize)]
pub(crate) struct UpdateNativePluginRequest {
    #[serde(default)]
    pub(crate) enabled: Option<bool>,
    #[serde(default)]
    pub(crate) settings: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) disconnect: bool,
}

pub(crate) async fn update_native_plugin_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
    Json(body): Json<UpdateNativePluginRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let entry = cfg.plugins.entry(id.clone()).or_default();
    if let Some(en) = body.enabled {
        entry.enabled = en;
    }
    if body.disconnect {
        entry.settings.clear();
        entry.account = None;
    } else {
        for (k, v) in body.settings {
            let trimmed = v.trim();
            if trimmed.is_empty() {
                entry.settings.remove(&k);
            } else {
                entry.settings.insert(k, trimmed.to_owned());
            }
        }
        // When a GitHub token is saved, verify against api.github.com if non-test token
        if id == "github"
            && let Some(tok) = entry.settings.get("token").cloned()
        {
            match primecortex_tools::verify_github_token(&tok).await {
                Ok(login) => {
                    entry.account = Some(login);
                }
                Err(e) => {
                    // Keep token saved if offline, report honest warning
                    entry.account = Some(format!("unverified ({e})"));
                }
            }
        }
    }
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let views = cfg.views();
    let view = views.into_iter().find(|v| v.id == id);
    Ok(Json(serde_json::json!({
        "ok": true,
        "plugin": view,
    })))
}

#[derive(Deserialize)]
pub(crate) struct GithubDeviceStartReq {
    #[serde(default)]
    pub(crate) client_id: String,
}

pub(crate) async fn github_device_start_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<GithubDeviceStartReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let cid = if body.client_id.trim().is_empty() {
        cfg.get_setting("github", "oauth_client_id")
            .unwrap_or_default()
    } else {
        body.client_id.trim().to_owned()
    };
    let start = primecortex_tools::start_github_device_flow(&cid)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "device": start })))
}

#[derive(Deserialize)]
pub(crate) struct GithubDevicePollReq {
    pub(crate) client_id: String,
    pub(crate) device_code: String,
}

pub(crate) async fn github_device_poll_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<GithubDevicePollReq>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let token = primecortex_tools::poll_github_device_flow(&body.client_id, &body.device_code)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let Some(tok) = token else {
        return Ok(Json(serde_json::json!({ "ok": true, "pending": true })));
    };
    let login = primecortex_tools::verify_github_token(&tok)
        .await
        .unwrap_or_else(|_| "authenticated".into());
    let dir = web_data_dir(&state);
    let mut cfg = primecortex_tools::NativePluginsConfig::load(&dir);
    let entry = cfg.plugins.entry("github".into()).or_default();
    entry.enabled = true;
    entry.settings.insert("token".into(), tok);
    entry
        .settings
        .insert("oauth_client_id".into(), body.client_id.trim().to_owned());
    entry.account = Some(login.clone());
    cfg.save(&dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(
        serde_json::json!({ "ok": true, "pending": false, "account": login }),
    ))
}
