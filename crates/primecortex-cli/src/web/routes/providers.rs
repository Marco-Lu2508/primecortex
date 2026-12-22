//! Provider catalog handlers: live model discovery, discovered-model
//! persistence, provider listing, and model fetching.

use super::*;

pub(crate) const DISCOVERED_MODELS_FILE: &str = "discovered-models.json";

/// Load cached per-provider live-discovered model IDs from `<data_dir>/discovered-models.json`.
pub(crate) fn load_discovered_models(
    data_dir: &std::path::Path,
) -> std::collections::BTreeMap<String, Vec<String>> {
    std::fs::read_to_string(data_dir.join(DISCOVERED_MODELS_FILE))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persist live-discovered model IDs atomically (`0o600` on Unix) under `<data_dir>/discovered-models.json`.
pub(crate) fn save_discovered_models(
    data_dir: &std::path::Path,
    map: &std::collections::BTreeMap<String, Vec<String>>,
) -> std::result::Result<(), String> {
    std::fs::create_dir_all(data_dir).map_err(|e| format!("mkdir {}: {e}", data_dir.display()))?;
    let path = data_dir.join(DISCOVERED_MODELS_FILE);
    let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(map).map_err(|e| format!("serialize: {e}"))?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("open tmp: {e}"))?;
        f.write_all(json.as_bytes())
            .map_err(|e| format!("write tmp: {e}"))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, &json).map_err(|e| format!("write tmp: {e}"))?;
    }
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename: {e}"))?;
    Ok(())
}

/// `POST /api/providers/{id}/discover` — live-discover available models/deployments directly
/// from the configured provider account (Azure AI Foundry, Google Vertex, Gemini API, or OpenAI-compatible).
pub(crate) async fn discover_provider_models_handler(
    State(state): State<Arc<WebState>>,
    axum::extract::Path(provider_id): axum::extract::Path<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::Provider as _;
    use primecortex_provider::catalog::{ProvidersConfig, find_provider};
    use primecortex_provider::models_dev::{ModelsDevCatalog, resolve_model_info};
    use primecortex_provider::routing::WireKind;

    let dir = state
        .data_dir
        .as_deref()
        .ok_or_else(|| err_json(StatusCode::BAD_REQUEST, "data_dir not configured"))?;
    let mut cfg = ProvidersConfig::load(dir).unwrap_or_default();
    let mcat = ModelsDevCatalog::load_cached(dir);
    let pid = provider_id.trim().to_owned();

    let (wire, api_key, base_url, model_name, region) =
        if let Some(custom) = cfg.custom_providers.get(&pid) {
            (
                custom.wire,
                custom.api_key.clone(),
                custom.base_url.clone(),
                custom.default_model.clone(),
                None,
            )
        } else if let Some(spec) = find_provider(&pid) {
            (
                spec.wire,
                cfg.effective_key(spec).unwrap_or_default(),
                cfg.effective_base_url(spec),
                cfg.effective_model(spec),
                cfg.providers.get(spec.id).and_then(|e| e.region.clone()),
            )
        } else {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                &format!("provider `{pid}` not found"),
            ));
        };

    // WEB-10 (connect time): never send the stored API key to a
    // base_url whose host resolves to a non-public address.
    if !base_url.trim().is_empty() {
        let candidate =
            if base_url.trim().starts_with("http://") || base_url.trim().starts_with("https://") {
                base_url.trim().to_owned()
            } else {
                format!("https://{}", base_url.trim())
            };
        super::security::validate_provider_base_url_resolved(&candidate)
            .await
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e))?;
    }

    let discovered_infos = match wire {
        WireKind::AzureFoundry => {
            let prov = primecortex_provider::azure_foundry::AzureFoundryProvider::new(
                primecortex_provider::azure_foundry::AzureFoundryConfig {
                    endpoint: base_url,
                    auth: primecortex_provider::azure_foundry::AzureAuth::ApiKey(api_key),
                    deployment: model_name.clone(),
                    wire: primecortex_provider::azure_foundry::AzureFoundryWire::infer_for_model(
                        &model_name,
                    ),
                    api_version: primecortex_provider::azure_foundry::DEFAULT_AZURE_API_VERSION
                        .to_owned(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        WireKind::Gemini => {
            let prov = primecortex_provider::gemini::GeminiProvider::new(
                primecortex_provider::gemini::GeminiConfig {
                    base_url,
                    api_key,
                    model: model_name.clone(),
                    slug: pid.clone(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        WireKind::Vertex => {
            let loc = region.unwrap_or_else(|| "global".to_owned());
            let host = format!(
                "https://{}",
                primecortex_provider::vertex::vertex_host_for_location(&loc)
            );
            let normalized_base = if base_url.trim().is_empty() {
                host
            } else if base_url.trim().starts_with("http://")
                || base_url.trim().starts_with("https://")
            {
                base_url.trim().to_owned()
            } else {
                format!("https://{}", base_url.trim())
            };
            let (auth, sa_project) =
                if !api_key.trim().is_empty() && api_key.trim().starts_with('{') {
                    primecortex_provider::vertex::VertexAuth::from_json_str(&api_key)
                        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
                } else if !api_key.trim().is_empty() {
                    (
                        primecortex_provider::vertex::VertexAuth::StaticBearer(api_key),
                        None,
                    )
                } else {
                    primecortex_provider::vertex::VertexAuth::from_adc()
                        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
                };
            let project_id = sa_project
                .or_else(|| std::env::var("GOOGLE_CLOUD_PROJECT").ok())
                .or_else(|| std::env::var("VERTEX_PROJECT_ID").ok())
                .unwrap_or_default();
            let prov = primecortex_provider::vertex::VertexProvider::new(
                primecortex_provider::vertex::VertexConfig {
                    project_id,
                    location: loc,
                    model: model_name.clone(),
                    wire: primecortex_provider::vertex::VertexWire::Gemini,
                    auth,
                    api_version: primecortex_provider::vertex::DEFAULT_VERTEX_API_VERSION
                        .to_owned(),
                    endpoint_override: Some(normalized_base),
                    labels: std::collections::BTreeMap::new(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
        _ => {
            let prov = primecortex_provider::openai_compatible::OpenAiCompatibleProvider::new(
                primecortex_provider::openai_compatible::OpenAiCompatibleConfig {
                    base_url,
                    api_key,
                    model: model_name.clone(),
                    slug: pid.clone(),
                    retry: primecortex_provider::retry::RetryConfig::default(),
                },
            );
            prov.list_models().await
        }
    }
    .map_err(|e| {
        err_json(
            StatusCode::BAD_GATEWAY,
            &format!("live discovery failed: {e}"),
        )
    })?;

    let ids: Vec<String> = discovered_infos.into_iter().map(|m| m.id).collect();
    let mut cache = load_discovered_models(dir);
    cache.insert(pid.clone(), ids.clone());
    let _ = save_discovered_models(dir, &cache);

    // Enable `only_discovered` on the saved provider so the chat picker shows real
    // account models exclusively (models.dev serves metadata only).
    if let Some(entry) = cfg.providers.get_mut(&pid) {
        entry.only_discovered = true;
        let _ = cfg.save(dir);
    } else if let Some(custom) = cfg.custom_providers.get_mut(&pid) {
        custom.only_discovered = true;
        let _ = cfg.save(dir);
    }

    let infos: Vec<_> = ids
        .iter()
        .map(|id| resolve_model_info(Some(&mcat), &pid, id))
        .collect();
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider_id": pid,
        "count": ids.len(),
        "models": ids,
        "models_info": infos,
        "only_discovered": true,
    })))
}

#[derive(Deserialize)]
pub(crate) struct UpdateProviderModelsBody {
    #[serde(default)]
    pub(crate) allowed_models: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) only_discovered: Option<bool>,
}

/// `POST /api/providers/{id}/models` — live-update a provider's explicit `allowed_models`
/// ("Meine Modelle") and `only_discovered` flag in `providers.json` without restart.
pub(crate) async fn update_provider_models_handler(
    State(state): State<Arc<WebState>>,
    AxPath(pid): AxPath<String>,
    Json(body): Json<UpdateProviderModelsBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut cfg = primecortex_provider::catalog::ProvidersConfig::load(dir).unwrap_or_default();
    let cleaned_allowed = body.allowed_models.map(|list| {
        let mut dedup = Vec::new();
        for raw in list {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !dedup.iter().any(|x| x == trimmed) {
                dedup.push(trimmed.to_owned());
            }
        }
        dedup
    });

    if let Some(custom) = cfg.custom_providers.get_mut(&pid) {
        if let Some(list) = cleaned_allowed {
            custom.allowed_models = if list.is_empty() { None } else { Some(list) };
        }
        if let Some(od) = body.only_discovered {
            custom.only_discovered = od;
        }
        let out_allowed = custom.allowed_models.clone().unwrap_or_default();
        let out_od = custom.only_discovered;
        cfg.save(dir).map_err(|e| store_err(&e))?;
        return Ok(Json(serde_json::json!({
            "ok": true,
            "provider": pid,
            "allowed_models": out_allowed,
            "only_discovered": out_od,
        })));
    }

    if !cfg.providers.contains_key(&pid)
        && primecortex_provider::catalog::find_provider(&pid).is_none()
    {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown provider `{pid}`"),
        ));
    }
    let entry = cfg.providers.entry(pid.clone()).or_default();
    if let Some(list) = cleaned_allowed {
        entry.allowed_models = if list.is_empty() { None } else { Some(list) };
    }
    if let Some(od) = body.only_discovered {
        entry.only_discovered = od;
    }
    let out_allowed = entry.allowed_models.clone().unwrap_or_default();
    let out_od = entry.only_discovered;
    cfg.save(dir).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "provider": pid,
        "allowed_models": out_allowed,
        "only_discovered": out_od,
    })))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListProvidersQuery {
    #[serde(default)]
    pub(crate) configured: bool,
}

pub(crate) async fn list_providers(
    State(state): State<Arc<WebState>>,
    axum::extract::Query(query): axum::extract::Query<ListProvidersQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    use primecortex_provider::catalog::{
        PROVIDER_CATALOG, ProvidersConfig, endpoint_presets_for, mask_key,
    };
    use primecortex_provider::models_dev::{ModelsDevCatalog, resolve_model_info};
    use primecortex_provider::oauth::{OAuthTokenStore, find_oauth_profile};

    let cfg = state
        .data_dir
        .as_deref()
        .and_then(|d| ProvidersConfig::load(d).ok())
        .unwrap_or_default();
    let mcat = state
        .data_dir
        .as_deref()
        .map(ModelsDevCatalog::load_cached)
        .unwrap_or_default();
    let oauth_store = state
        .data_dir
        .as_deref()
        .and_then(|d| OAuthTokenStore::load(d).ok())
        .unwrap_or_default();
    let discovered_map = state
        .data_dir
        .as_deref()
        .map(load_discovered_models)
        .unwrap_or_default();

    let active_resolved = cfg.resolve_active_any(None);
    let active_provider = cfg
        .active_provider
        .clone()
        .or_else(|| active_resolved.as_ref().map(|r| r.id.clone()))
        .unwrap_or_else(|| state.provider_slug.clone());
    let active_model = cfg
        .active_model
        .clone()
        .or_else(|| active_resolved.as_ref().map(|r| r.model.clone()))
        .unwrap_or_else(|| state.model.clone());
    let active_model_info = resolve_model_info(Some(&mcat), &active_provider, &active_model);

    let mut seen_ids = std::collections::HashSet::new();
    let mut list: Vec<serde_json::Value> = cfg
        .custom_providers
        .values()
        .map(|c| {
            seen_ids.insert(c.id.clone());
            let mut model_ids: Vec<String> = Vec::new();
            let mut models_info = Vec::new();
            let disc = discovered_map.get(&c.id);
            let allowed = c.allowed_models.as_deref().filter(|a| !a.is_empty());
            let models_source = if let Some(allowed_ids) = allowed {
                for id in allowed_ids {
                    if !model_ids.iter().any(|x| x == id) {
                        model_ids.push(id.clone());
                        models_info.push(resolve_model_info(Some(&mcat), &c.id, id));
                    }
                }
                "custom"
            } else if let Some(disc_ids) = disc.filter(|d| !d.is_empty()) {
                for id in disc_ids {
                    if !model_ids.iter().any(|x| x == id) {
                        model_ids.push(id.clone());
                        models_info.push(resolve_model_info(Some(&mcat), &c.id, id));
                    }
                }
                "discovered"
            } else {
                "custom"
            };
            if !c.default_model.trim().is_empty()
                && !model_ids.iter().any(|x| x == &c.default_model)
            {
                model_ids.insert(0, c.default_model.clone());
                models_info.insert(0, resolve_model_info(Some(&mcat), &c.id, &c.default_model));
            }
            let chat_models_info: Vec<_> = models_info
                .iter()
                .filter(|m| !primecortex_provider::catalog::is_non_chat_model(&m.id))
                .cloned()
                .collect();
            serde_json::json!({
                "id": c.id,
                "name": c.name,
                "category": "Custom",
                "wire": c.wire.as_str(),
                "status": if c.api_key.is_empty() { "local" } else { "saved" },
                "masked_key": mask_key(&c.api_key),
                "base_url": c.base_url,
                "default_model": c.default_model,
                "models": model_ids,
                "models_info": models_info,
                "chat_models_info": chat_models_info,
                "allowed_models": c.allowed_models.clone().unwrap_or_default(),
                "only_discovered": c.only_discovered,
                "discovered_count": disc.map_or(0, Vec::len),
                "models_source": models_source,
                "endpoint_presets": [],
                "oauth": serde_json::Value::Null,
                "key_optional": true,
                "is_custom": true,
                "active": active_provider == c.id,
            })
        })
        .collect();

    for spec in PROVIDER_CATALOG {
        seen_ids.insert(spec.id.to_owned());
        let key = cfg.effective_key(spec).unwrap_or_default();
        let saved_entry = cfg.providers.get(spec.id);
        let dyn_entry = mcat.providers.get(spec.id);
        let disc_entry = discovered_map.get(spec.id).filter(|d| !d.is_empty());
        let allowed_entry = saved_entry
            .and_then(|e| e.allowed_models.as_deref())
            .filter(|a| !a.is_empty());
        let only_discovered = saved_entry.is_some_and(|e| e.only_discovered);

        let mut model_ids: Vec<String> = Vec::new();
        let mut models_info = Vec::new();

        // Exclusive model selection:
        // 1. Explicit `allowed_models` ("Meine Modelle") is authoritative — `models.dev`
        //    is used ONLY for metadata enrichment (context, vision, reasoning, pricing).
        // 2. Otherwise, if live `discovered-models.json` has entries for this provider,
        //    use those real account deployments exclusively (never glue 90+ un-deployed
        //    `models.dev` catalog entries onto the account!).
        // 3. Only if neither exists (and `!only_discovered`), fall back to the `models.dev`
        //    dynamic catalog (or offline fallback).
        let models_source = if let Some(allowed_ids) = allowed_entry {
            for id in allowed_ids {
                if !model_ids.iter().any(|x| x == id) {
                    model_ids.push(id.clone());
                    models_info.push(resolve_model_info(Some(&mcat), spec.id, id));
                }
            }
            "custom"
        } else if let Some(disc_ids) = disc_entry {
            for id in disc_ids {
                if !model_ids.iter().any(|x| x == id) {
                    model_ids.push(id.clone());
                    models_info.push(resolve_model_info(Some(&mcat), spec.id, id));
                }
            }
            "discovered"
        } else if !only_discovered {
            if let Some(de) = dyn_entry {
                for m in &de.models {
                    if !model_ids.iter().any(|x| x == &m.id) {
                        model_ids.push(m.id.clone());
                        models_info.push(m.clone());
                    }
                }
            }
            if model_ids.is_empty() {
                for &m in spec.models {
                    if !model_ids.iter().any(|x| x == m) {
                        model_ids.push(m.to_owned());
                        models_info.push(resolve_model_info(Some(&mcat), spec.id, m));
                    }
                }
            }
            "catalog"
        } else {
            "discovered"
        };

        // Always include the user's saved default_model if custom/free-form
        let eff_model = cfg.effective_model(spec);
        if !eff_model.trim().is_empty() && !model_ids.iter().any(|x| x == &eff_model) {
            model_ids.insert(0, eff_model.clone());
            models_info.insert(0, resolve_model_info(Some(&mcat), spec.id, &eff_model));
        }

        // Chat picker list filters out embedding / pure-TTS / pure-image-or-video / moderation models
        let mut chat_models_info: Vec<_> = models_info
            .iter()
            .filter(|m| !primecortex_provider::catalog::is_non_chat_model(&m.id))
            .cloned()
            .collect();
        if chat_models_info.is_empty() {
            chat_models_info = models_info.clone();
        }

        let oauth_info = find_oauth_profile(spec.id).map(|prof| {
            let stored = oauth_store.get(spec.id);
            serde_json::json!({
                "supported": true,
                "profile_id": prof.provider_id,
                "label": prof.label,
                "flow": prof.flow,
                "note": prof.note,
                "connected": stored.is_some(),
                "summary": stored.map(|t| t.safe_summary()),
            })
        });
        let status = if oauth_store.get(spec.id).is_some() {
            "oauth"
        } else {
            cfg.status_label(spec)
        };
        let saved_region = saved_entry.and_then(|e| e.region.clone());
        list.push(serde_json::json!({
            "id": spec.id,
            "name": spec.name,
            "category": spec.category.label(),
            "wire": spec.wire.as_str(),
            "status": status,
            "masked_key": mask_key(&key),
            "base_url": cfg.effective_base_url(spec),
            "region": saved_region,
            "default_model": eff_model,
            "models": model_ids,
            "models_info": models_info,
            "chat_models_info": chat_models_info,
            "allowed_models": saved_entry.and_then(|e| e.allowed_models.clone()).unwrap_or_default(),
            "only_discovered": only_discovered,
            "discovered_count": disc_entry.map_or(0, Vec::len),
            "models_source": models_source,
            "endpoint_presets": endpoint_presets_for(spec.id),
            "oauth": oauth_info,
            "key_optional": spec.key_optional,
            "is_custom": false,
            "note": spec.note,
            "active": active_provider == spec.id,
        }));
    }

    // Append every additional provider from models.dev cache (330+ OpenCode catalog parity!).
    for (pid, de) in &mcat.providers {
        if seen_ids.contains(pid) || de.models.is_empty() {
            continue;
        }
        let saved = cfg.providers.get(pid);
        let has_env = !de.env_var.is_empty() && std::env::var(&de.env_var).is_ok();
        let status = if saved.is_some_and(|e| !e.api_key.is_empty()) {
            "saved"
        } else if has_env {
            "env"
        } else {
            "not set"
        };
        let def_model = saved
            .and_then(|e| e.default_model.clone())
            .or_else(|| de.models.first().map(|m| m.id.clone()))
            .unwrap_or_default();
        let model_ids: Vec<String> = de.models.iter().map(|m| m.id.clone()).collect();
        let models_info: Vec<_> = de.models.clone();
        list.push(serde_json::json!({
            "id": de.id,
            "name": de.name,
            "category": "OpenCode",
            "wire": de.wire.as_str(),
            "status": status,
            "masked_key": saved.map(|e| mask_key(&e.api_key)).unwrap_or_default(),
            "base_url": saved.and_then(|e| e.base_url.clone()).unwrap_or_else(|| de.base_url.clone()),
            "default_model": def_model,
            "models": model_ids,
            "models_info": models_info,
            "endpoint_presets": endpoint_presets_for(&de.id),
            "oauth": serde_json::Value::Null,
            "key_optional": false,
            "is_custom": false,
            "note": format!("Synced from models.dev ({} models)", de.models.len()),
            "active": active_provider == de.id,
        }));
    }

    let list: Vec<serde_json::Value> = if query.configured {
        list.into_iter()
            .filter(|entry| {
                let status = entry
                    .get("status")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("missing");
                let is_active = entry
                    .get("active")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                is_active || (status != "missing" && status != "none")
            })
            .collect()
    } else {
        list
    };
    let active_provider = primecortex_provider::canonical_provider_slug(&active_provider);

    Ok(Json(serde_json::json!({
        "active_provider": active_provider,
        "active_model": active_model,
        "active_model_info": active_model_info,
        "reasoning_effort": cfg.reasoning_effort.unwrap_or_else(|| "high".to_owned()),
        "models_dev_synced_at": mcat.synced_at_unix,
        "models_dev_provider_count": mcat.provider_count(),
        "models_dev_model_count": mcat.model_count(),
        "theme": cfg.theme.unwrap_or_else(|| "copper-graphite".to_owned()),
        "providers": list,
    })))
}

pub(crate) async fn fetch_provider_models(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let cfg = state
        .data_dir
        .as_deref()
        .and_then(|d| primecortex_provider::catalog::ProvidersConfig::load(d).ok())
        .unwrap_or_default();
    let models = cfg.fetch_models_for(&id).await.map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "provider": id, "models": models }),
    ))
}
