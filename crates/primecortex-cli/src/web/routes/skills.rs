//! Skills handlers: curated catalog, template install, and
//! skill list/get/save.

use super::*;


pub(crate) async fn list_skills_catalog() -> Json<serde_json::Value> {
    let cat: Vec<serde_json::Value> = primecortex_skills::SkillRegistry::curated_catalog()
        .iter()
        .map(|s| {
            serde_json::json!({
                "name": s.name,
                "description": s.description,
                "when_to_use": s.when_to_use,
            })
        })
        .collect();
    Json(serde_json::json!({ "catalog": cat }))
}


#[derive(Deserialize)]
pub(crate) struct InstallSkillBody {
    pub(crate) name: String,
}


pub(crate) async fn install_skill_template(
    State(state): State<Arc<WebState>>,
    Json(body): Json<InstallSkillBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.skills_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills_dir not attached",
        ));
    };
    let tpl = primecortex_skills::SkillRegistry::curated_catalog()
        .iter()
        .find(|s| s.name == body.name)
        .ok_or_else(|| err_json(StatusCode::NOT_FOUND, "skill template not found"))?;
    let _ = std::fs::create_dir_all(dir);
    let mut reg = primecortex_skills::SkillRegistry::load_dir(dir).unwrap_or_default();
    let wtu = tpl.when_to_use.iter().map(|s| (*s).to_owned()).collect();
    reg.create_template(dir, tpl.name, tpl.description, wtu, tpl.instructions)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(Json(serde_json::json!({ "ok": true, "name": tpl.name })))
}


#[derive(Deserialize)]
pub(crate) struct SkillUpsertRequest {
    pub(crate) raw: String,
}


pub(crate) fn load_web_skills_registry(
    state: &WebState,
) -> Result<primecortex_skills::SkillRegistry, (StatusCode, Json<serde_json::Value>)> {
    let personal_dir = state.skills_dir.clone().unwrap_or_default();
    let ws_candidate = std::path::Path::new(&state.cwd)
        .join(".primecortex")
        .join("skills");
    let ws_dir = ws_candidate.is_dir().then_some(ws_candidate);
    let team_dir = std::env::var("PRIMECORTEX_TEAM_SKILLS_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .filter(|p| p.is_dir());
    if !personal_dir.is_dir() && ws_dir.is_none() && team_dir.is_none() {
        return Ok(primecortex_skills::SkillRegistry::new());
    }
    primecortex_skills::SkillRegistry::load_layered(
        &personal_dir,
        ws_dir.as_deref(),
        team_dir.as_deref(),
    )
    .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))
}


pub(crate) async fn list_skills(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let reg = load_web_skills_registry(&state)?;
    let rows: Vec<serde_json::Value> = reg
        .names()
        .into_iter()
        .filter_map(|n| reg.get(&n))
        .map(|doc| {
            let layer = format!("{:?}", reg.layer_of(&doc.name)).to_lowercase();
            serde_json::json!({
                "name": doc.name,
                "description": doc.description,
                "status": format!("{:?}", doc.status).to_lowercase(),
                "scope": doc.scope,
                "layer": layer,
                "eval_score": doc.eval_score,
            })
        })
        .collect();
    Ok(Json(serde_json::json!({"skills": rows})))
}


pub(crate) async fn get_skill(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let reg = load_web_skills_registry(&state)?;
    let Some(doc) = reg.get(&name) else {
        return Err(err_json(
            StatusCode::NOT_FOUND,
            &format!("unknown skill `{name}`"),
        ));
    };
    let layer = format!("{:?}", reg.layer_of(&doc.name)).to_lowercase();
    Ok(Json(serde_json::json!({
        "name": doc.name,
        "description": doc.description,
        "status": format!("{:?}", doc.status).to_lowercase(),
        "layer": layer,
        "raw": primecortex_skills::render_skill_md(doc),
    })))
}


pub(crate) async fn save_skill(
    State(state): State<Arc<WebState>>,
    Json(req): Json<SkillUpsertRequest>,
) -> Result<(StatusCode, Json<serde_json::Value>), (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = &state.skills_dir else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "skills directory not attached",
        ));
    };
    let doc = primecortex_skills::parse_skill_md(&req.raw)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let mut reg = if dir.exists() {
        primecortex_skills::SkillRegistry::load_dir(dir)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?
    } else {
        primecortex_skills::SkillRegistry::new()
    };
    let path = reg
        .save(dir, &doc)
        .map_err(|e| err_json(StatusCode::BAD_REQUEST, &e.to_string()))?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::json!({"name": doc.name, "path": path.display().to_string()})),
    ))
}
