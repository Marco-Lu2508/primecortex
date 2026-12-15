//! Provider connection handlers: connect/custom/use provider,
//! models.dev sync, and provider OAuth start/exchange/disconnect.

use super::*;

#[derive(Deserialize)]
pub(crate) struct ConnectProviderBody {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) api_key: String,
    pub(crate) base_url: Option<String>,
    pub(crate) default_model: Option<String>,
    pub(crate) region: Option<String>,
    pub(crate) deployment: Option<String>,
    #[serde(default)]
    pub(crate) allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) only_discovered: Option<bool>,
    #[serde(default = "default_true_web")]
    pub(crate) activate: bool,
}

pub(crate) const fn default_true_web() -> bool {
    true
}

pub(crate) async fn connect_provider(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(body): Json<ConnectProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    let peer_ip = peer.0;
    // Persisting a NEW provider base_url redirects where API keys
    // are sent: step-up re-auth + SSRF validation, audited. Saving
    // the already-stored base_url (key/model edits) needs no step-up.
    let requested_base = body.base_url.clone().filter(|s| !s.trim().is_empty());
    if let Some(u) = &requested_base {
        super::security::validate_provider_base_url_resolved(u)
            .await
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e))?;
        let current_base = cfg
            .custom_providers
            .get(&body.id)
            .map(|c| c.base_url.clone())
            .or_else(|| {
                primecortex_provider::catalog::find_provider(&body.id)
                    .map(|spec| cfg.effective_base_url(spec))
            });
        if current_base.as_deref() != Some(u.trim())
            && !step_up_satisfied(&state, &headers, peer_ip).await
        {
            return Err(err_json(
                StatusCode::FORBIDDEN,
                "changing a provider base_url requires step-up authentication (POST /api/auth/step-up)",
            ));
        }
    }
    let cleaned_allowed = body.allowed_models.clone().map(|list| {
        let mut dedup = Vec::new();
        for raw in list {
            let t = raw.trim();
            if !t.is_empty() && !dedup.iter().any(|x| x == t) {
                dedup.push(t.to_owned());
            }
        }
        dedup
    });

    // Update existing custom provider cleanly when edited via the standard Configure modal.
    if let Some(custom) = cfg.custom_providers.get_mut(&body.id) {
        if !body.api_key.trim().is_empty() {
            custom.api_key = body.api_key.clone();
        }
        if let Some(u) = body.base_url.clone().filter(|s| !s.trim().is_empty()) {
            custom.base_url = u;
        }
        if let Some(m) = body.default_model.clone().filter(|s| !s.trim().is_empty()) {
            custom.default_model = m;
        }
        if let Some(list) = cleaned_allowed {
            custom.allowed_models = if list.is_empty() { None } else { Some(list) };
        }
        if let Some(od) = body.only_discovered {
            custom.only_discovered = od;
        }
        let cid = custom.id.clone();
        let cmodel = custom.default_model.clone();
        if body.activate {
            cfg.active_provider = Some(cid.clone());
            cfg.active_model = Some(cmodel.clone());
        }
        cfg.save(dir).map_err(|e| store_err(&e))?;
        if requested_base.is_some() {
            let actor = current_user_id(&state, &headers, peer_ip)
                .await
                .unwrap_or_else(|| "-".to_owned());
            super::security::audit_web_event(&state, "provider_base_url_change", &actor, &body.id);
        }
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": cid,
            "model": cmodel,
        })));
    }

    if let Ok(spec) = cfg.connect_provider(
        &body.id,
        body.api_key.clone(),
        body.base_url.clone().filter(|s| !s.trim().is_empty()),
        body.default_model.clone().filter(|s| !s.trim().is_empty()),
        body.activate,
    ) {
        if let Some(entry) = cfg.providers.get_mut(spec.id) {
            if let Some(r) = body.region.filter(|s| !s.trim().is_empty()) {
                entry.region = Some(r);
            }
            if let Some(d) = body.deployment.filter(|s| !s.trim().is_empty()) {
                entry.deployment = Some(d);
            }
            if let Some(list) = cleaned_allowed {
                entry.allowed_models = if list.is_empty() { None } else { Some(list) };
            }
            if let Some(od) = body.only_discovered {
                entry.only_discovered = od;
            }
        }
        cfg.save(dir).map_err(|e| store_err(&e))?;
        if requested_base.is_some() {
            let actor = current_user_id(&state, &headers, peer_ip)
                .await
                .unwrap_or_else(|| "-".to_owned());
            super::security::audit_web_event(&state, "provider_base_url_change", &actor, &body.id);
        }
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": spec.id,
            "model": cfg.effective_model(spec),
        })));
    }
    // Dynamic provider from models.dev cache: save as a custom/synced provider entry.
    let mcat = primecortex_provider::models_dev::ModelsDevCatalog::load_cached(dir);
    if let Some(de) = mcat.providers.get(&body.id) {
        let model = body
            .default_model
            .filter(|s| !s.trim().is_empty())
            .or_else(|| de.models.first().map(|m| m.id.clone()))
            .unwrap_or_else(|| "default".to_owned());
        let base_url = body
            .base_url
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| de.base_url.clone());
        cfg.save_custom_provider(
            primecortex_provider::catalog::CustomProviderSpec {
                id: de.id.clone(),
                name: de.name.clone(),
                wire: de.wire,
                base_url,
                api_key: body.api_key,
                default_model: model.clone(),
                enabled: true,
                allowed_models: cleaned_allowed.filter(|l| !l.is_empty()),
                only_discovered: body.only_discovered.unwrap_or(false),
            },
            body.activate,
        )
        .map_err(|e| store_err(&e))?;
        cfg.save(dir).map_err(|e| store_err(&e))?;
        if requested_base.is_some() {
            let actor = current_user_id(&state, &headers, peer_ip)
                .await
                .unwrap_or_else(|| "-".to_owned());
            super::security::audit_web_event(&state, "provider_base_url_change", &actor, &body.id);
        }
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": de.id,
            "model": model,
        })));
    }
    Err(err_json(
        StatusCode::BAD_REQUEST,
        &format!("unknown provider: {}", body.id),
    ))
}

#[derive(Deserialize)]
pub(crate) struct CustomProviderBody {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) wire: String,
    pub(crate) base_url: String,
    #[serde(default)]
    pub(crate) api_key: String,
    #[serde(default)]
    pub(crate) default_model: String,
}

pub(crate) async fn save_custom_provider(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: HeaderMap,
    Json(body): Json<CustomProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::catalog::{CustomProviderSpec, ProvidersConfig, WireKind};
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let peer_ip = peer.0;
    // A custom provider persists an arbitrary base_url + API key:
    // step-up re-auth + SSRF validation, audited.
    super::security::validate_provider_base_url_resolved(&body.base_url)
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e))?;
    if !step_up_satisfied(&state, &headers, peer_ip).await {
        return Err(err_json(
            StatusCode::FORBIDDEN,
            "saving a custom provider base_url requires step-up authentication (POST /api/auth/step-up)",
        ));
    }
    let wire = match body.wire.as_str() {
        "responses" => WireKind::Responses,
        "messages" => WireKind::Messages,
        "gemini" => WireKind::Gemini,
        "vertex" => WireKind::Vertex,
        "azure_foundry" | "foundry" | "azure" => WireKind::AzureFoundry,
        _ => WireKind::ChatCompletions,
    };
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let id = body.id.clone();
    let model = if body.default_model.trim().is_empty() {
        "default".to_owned()
    } else {
        body.default_model
    };
    cfg.save_custom_provider(
        CustomProviderSpec {
            id: body.id,
            name: body.name,
            wire,
            base_url: body.base_url,
            api_key: body.api_key,
            default_model: model.clone(),
            enabled: true,
            allowed_models: None,
            only_discovered: false,
        },
        true,
    )
    .map_err(|e| store_err(&e))?;
    cfg.save(dir).map_err(|e| store_err(&e))?;
    let actor = current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or_else(|| "-".to_owned());
    super::security::audit_web_event(&state, "provider_custom_save", &actor, &id);
    Ok(Json(
        serde_json::json!({"ok": true, "provider": id, "model": model}),
    ))
}

#[derive(Deserialize)]
pub(crate) struct UseProviderBody {
    pub(crate) provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) theme: Option<String>,
    pub(crate) reasoning_effort: Option<String>,
}

pub(crate) async fn use_provider(
    State(state): State<Arc<WebState>>,
    Json(body): Json<UseProviderBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    if let Some(p) = body.provider.filter(|s| !s.trim().is_empty()) {
        cfg.active_provider = Some(p);
    }
    if let Some(m) = body.model.filter(|s| !s.trim().is_empty()) {
        cfg.active_model = Some(m);
    }
    if let Some(t) = body.theme.filter(|s| !s.trim().is_empty()) {
        cfg.theme = Some(t);
    }
    if let Some(re) = body.reasoning_effort.filter(|s| !s.trim().is_empty()) {
        cfg.reasoning_effort = Some(re.trim().to_ascii_lowercase());
    }
    cfg.save(dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "active_provider": cfg.active_provider,
        "active_model": cfg.active_model,
        "reasoning_effort": cfg.reasoning_effort,
        "theme": cfg.theme,
    })))
}

pub(crate) async fn sync_models_dev_handler(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let url = std::env::var("PRIMECORTEX_MODELS_DEV_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| primecortex_provider::models_dev::MODELS_DEV_API_URL.to_owned());
    let cat = primecortex_provider::models_dev::ModelsDevCatalog::sync_from_url(&url, &dir)
        .await
        .map_err(|e| err_json(StatusCode::BAD_GATEWAY, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "providers": cat.provider_count(),
        "models": cat.model_count(),
        "synced_at_unix": cat.synced_at_unix,
    })))
}

#[derive(Deserialize)]
pub(crate) struct OAuthStartBody {
    pub(crate) provider: String,
    #[serde(default)]
    pub(crate) client_id: Option<String>,
    #[serde(default)]
    pub(crate) redirect_uri: Option<String>,
}

pub(crate) async fn oauth_start_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OAuthStartBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(prof) = primecortex_provider::oauth::find_oauth_profile(&body.provider) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("OAuth not configured for provider {}", body.provider),
        ));
    };
    let sess = primecortex_provider::oauth::start_pkce_session(
        prof,
        body.client_id.as_deref(),
        body.redirect_uri.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let auth_url = sess.authorize_url.clone();
    let state_param = sess.state.clone();
    let redirect = sess.redirect_uri.clone();
    state
        .pending_oauth
        .lock()
        .await
        .insert(prof.provider_id.to_owned(), sess);
    Ok(Json(serde_json::json!({
        "provider": prof.provider_id,
        "label": prof.label,
        "authorize_url": auth_url,
        "redirect_uri": redirect,
        "state": state_param,
        "note": prof.note,
    })))
}

#[derive(Deserialize)]
pub(crate) struct OAuthExchangeBody {
    pub(crate) provider: String,
    #[serde(default)]
    pub(crate) code: Option<String>,
    #[serde(default)]
    pub(crate) access_token: Option<String>,
    #[serde(default)]
    pub(crate) refresh_token: Option<String>,
    #[serde(default)]
    pub(crate) client_id: Option<String>,
}

pub(crate) async fn oauth_exchange_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<OAuthExchangeBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let Some(prof) = primecortex_provider::oauth::find_oauth_profile(&body.provider) else {
        return Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("OAuth not configured for provider {}", body.provider),
        ));
    };
    let token = if let Some(direct) = body.access_token.filter(|s| !s.trim().is_empty()) {
        primecortex_provider::oauth::StoredOAuthToken {
            access_token: direct.trim().to_owned(),
            refresh_token: body.refresh_token.filter(|s| !s.trim().is_empty()),
            token_type: "Bearer".into(),
            expires_at_unix: None,
            account_hint: Some("imported".into()),
            token_url: Some(prof.token_url.to_owned()),
            client_id: body.client_id,
        }
    } else {
        let code = body
            .code
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "code or access_token required"))?;
        let sess = state
            .pending_oauth
            .lock()
            .await
            .remove(prof.provider_id)
            .ok_or_else(|| {
                err_json(
                    StatusCode::BAD_REQUEST,
                    "no pending PKCE session; click Start OAuth first",
                )
            })?;
        primecortex_provider::oauth::exchange_pkce_code(
            prof,
            &sess,
            &code,
            body.client_id.as_deref(),
            None,
        )
        .await
        .map_err(|e| err_json(StatusCode::BAD_GATEWAY, &e.to_string()))?
    };
    let mut store = primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
    let summary = token.safe_summary();
    store
        .upsert(prof.provider_id, token, &dir)
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider": prof.provider_id,
        "oauth": summary,
    })))
}

pub(crate) async fn oauth_disconnect_handler(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let dir = web_data_dir(&state);
    let mut store = primecortex_provider::oauth::OAuthTokenStore::load(&dir).unwrap_or_default();
    let removed = store.remove(&id, &dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "ok": true, "removed": removed })))
}
