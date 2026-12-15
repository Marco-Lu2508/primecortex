//! Schedule and rules handlers: cron job CRUD/toggle and the
//! saved-rules document.

use super::*;

#[derive(Deserialize)]
pub(crate) struct CreateScheduleRequest {
    pub(crate) label: String,
    pub(crate) expression: String,
    pub(crate) zone: Option<String>,
    pub(crate) prompt: String,
}

pub(crate) async fn list_schedules(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Ok(Json(serde_json::json!({"jobs": []})));
    };
    let now = chrono::Utc::now();
    let jobs = reg
        .list()
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let rows: Vec<serde_json::Value> = jobs
        .into_iter()
        .map(|j| {
            let next = j.next_run_after(now).ok().map(|dt| dt.to_rfc3339());
            serde_json::json!({
                "id": j.id,
                "label": j.label,
                "expression": j.expression,
                "zone": j.zone,
                "prompt": j.payload.prompt,
                "paused": j.is_paused(),
                "next_run": next,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"jobs": rows})))
}

pub(crate) async fn create_schedule(
    State(state): State<Arc<WebState>>,
    Json(req): Json<CreateScheduleRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let zone = req.zone.unwrap_or_else(|| "UTC".to_owned());
    let job = reg
        .create(primecortex_orchestrate::NewJob::new(
            req.label,
            req.expression,
            zone,
            req.prompt,
        ))
        .await
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"id": job.id, "expression": job.expression})),
    ))
}

pub(crate) async fn toggle_schedule(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let job = reg
        .get(&id)
        .await
        .map_err(|e| err_json(StatusCode::NOT_FOUND, &e.to_string()))?;
    let updated = if job.is_paused() {
        reg.resume(&id).await
    } else {
        reg.pause(&id).await
    }
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(
        serde_json::json!({"id": updated.id, "paused": updated.is_paused()}),
    ))
}

pub(crate) async fn delete_schedule(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(reg) = &state.schedules else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "schedule registry not attached",
        ));
    };
    let removed = reg
        .remove(&id)
        .await
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({"deleted": removed, "id": id})))
}

#[derive(Deserialize)]
pub(crate) struct SaveRulesRequest {
    pub(crate) rules: Option<Vec<primecortex_core::rules::PolicyRule>>,
    pub(crate) raw_toml: Option<String>,
}

pub(crate) async fn get_rules(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let cwd_path = std::path::Path::new(&state.cwd);
    let set = primecortex_core::rules::PolicyRuleSet::load_default(
        state.data_dir.as_deref(),
        Some(cwd_path),
    )
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let raw_toml = toml::to_string_pretty(&set).unwrap_or_default();
    Ok(Json(serde_json::json!({
        "rules": set.rules,
        "raw_toml": raw_toml,
    })))
}

pub(crate) async fn save_rules(
    State(state): State<Arc<WebState>>,
    Json(req): Json<SaveRulesRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let set = if let Some(raw) = req.raw_toml {
        primecortex_core::rules::PolicyRuleSet::from_toml(&raw)
            .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?
    } else {
        primecortex_core::rules::PolicyRuleSet {
            rules: req.rules.unwrap_or_default(),
            ..primecortex_core::rules::PolicyRuleSet::default()
        }
    };
    std::fs::create_dir_all(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let path = dir.join("rules.toml");
    let rendered = toml::to_string_pretty(&set)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    std::fs::write(&path, rendered)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "path": path.display().to_string(),
        "count": set.rules.len(),
    })))
}
