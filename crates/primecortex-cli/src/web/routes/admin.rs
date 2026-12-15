//! Admin handlers: audit log + OTEL export, teams CRUD/run,
//! routines, and plugin management listing.

use super::*;


#[derive(Deserialize)]
pub(crate) struct AuditQuery {
    #[serde(default = "default_audit_days")]
    pub(crate) days: i64,
    #[serde(default = "default_audit_limit")]
    pub(crate) limit: usize,
}


pub(crate) const fn default_audit_days() -> i64 {
    90
}


pub(crate) const fn default_audit_limit() -> usize {
    100
}


pub(crate) async fn list_audit(
    State(state): State<Arc<WebState>>,
    Query(q): Query<AuditQuery>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let days = q.days.clamp(1, 365);
    let since = chrono::Utc::now().timestamp() - days * 86_400;
    let rows = state
        .store
        .query_action_audit(since, q.limit)
        .map_err(|e| store_err(&e))?;
    Ok(Json(
        serde_json::json!({ "days": days, "count": rows.len(), "rows": rows }),
    ))
}


pub(crate) async fn export_session_otel(
    State(state): State<Arc<WebState>>,
    AxPath(id_text): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let id = parse_id(&id_text)?;
    let doc = state
        .store
        .export_otel_json(id)
        .map_err(|e| store_err(&e))?;
    Ok(Json(doc))
}


pub(crate) async fn list_teams(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let teams = state.teams.list().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "teams": teams })))
}


pub(crate) async fn upsert_team(
    State(state): State<Arc<WebState>>,
    Json(team): Json<BotTeam>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let saved = state.teams.upsert(team).map_err(|e| store_err(&e))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "team": saved })),
    ))
}


#[derive(Deserialize)]
pub(crate) struct RunTeamBody {
    pub(crate) goal: String,
}


pub(crate) async fn run_team_handler(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
    Json(body): Json<RunTeamBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(team) = state.teams.get(&name).map_err(|e| store_err(&e))? else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown team `{name}`"),
        ));
    };
    let Some(provider) = state.provider.clone() else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "team runner requires delegation provider runtime",
        ));
    };
    let tools = state
        .tools
        .clone()
        .unwrap_or_else(|| Arc::new(ToolRegistry::new()));
    let out = run_team(
        &team,
        &body.goal,
        provider,
        tools,
        state.agent_cfg.clone(),
        state.cwd.clone(),
        tokio_util::sync::CancellationToken::new(),
    )
    .await
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    let members: Vec<serde_json::Value> = out
        .member_outcomes
        .iter()
        .map(|m| {
            serde_json::json!({
                "label": m.label,
                "status": m.status.kind(),
                "summary": m.summary,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({
        "team": out.team,
        "members": members,
        "synthesis": out.synthesis,
    })))
}


pub(crate) async fn list_routines(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let routines = state.routines.list().map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({ "routines": routines })))
}


pub(crate) async fn upsert_routine(
    State(state): State<Arc<WebState>>,
    Json(routine): Json<RoutineSpec>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let saved = state.routines.upsert(routine).map_err(|e| store_err(&e))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({ "routine": saved })),
    ))
}


pub(crate) async fn list_plugins(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let plugins = match &state.data_dir {
        Some(dir) => PluginStore::list(dir).map_err(|e| store_err(&e))?,
        None => PluginStore::bundled(),
    };
    let catalog = PluginStore::catalog();
    Ok(Json(
        serde_json::json!({ "plugins": plugins, "catalog": catalog }),
    ))
}


#[derive(Deserialize)]
pub(crate) struct PluginActionBody {
    pub(crate) action: String,
    pub(crate) name: String,
    pub(crate) description: Option<String>,
    pub(crate) enabled: Option<bool>,
}


pub(crate) async fn manage_plugins(
    State(state): State<Arc<WebState>>,
    Json(body): Json<PluginActionBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.data_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    match body.action.as_str() {
        "install" => {
            let m =
                PluginStore::install_from_catalog(dir, &body.name).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "create" => {
            let desc = body
                .description
                .unwrap_or_else(|| "Custom plugin".to_owned());
            let m =
                PluginStore::create_custom(dir, &body.name, &desc).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "toggle" => {
            let en = body.enabled.unwrap_or(true);
            let m = PluginStore::set_enabled(dir, &body.name, en).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "plugin": m})))
        }
        "remove" => {
            let removed = PluginStore::remove(dir, &body.name).map_err(|e| store_err(&e))?;
            Ok(Json(serde_json::json!({"ok": true, "removed": removed})))
        }
        other => Err(err_json(
            StatusCode::BAD_REQUEST,
            &format!("unknown plugin action `{other}`"),
        )),
    }
}
