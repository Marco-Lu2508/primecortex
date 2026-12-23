//! Mention parsing, agent/workspace listing, delegation task cards,
//! personal assistants, and the background-work counter.

use super::*;

// ---------------------------------------------------------------------------
// Mentions, agents, delegations, assistants, background counter
// (Codeg-parity wave 6.5: non-blocking handoffs as task cards)
// ---------------------------------------------------------------------------

/// One parsed `@`-mention target in a chat text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mention {
    /// `@agent:<id>` — delegate to a catalog agent.
    Agent(String),
    /// `@assistant:<name>` — delegate via a Personal Assistant.
    Assistant(String),
    /// `@file:<path>` — plain reference, stays in the lead's text.
    File(String),
    /// `@session:<uuid>` — plain reference to another session.
    Session(String),
    /// `@Computer` — operate this computer with `computer.use`
    /// (or Skydive when the user asks to watch).
    Computer,
    /// `@<AppName>` — operate that program; the name is only a
    /// hint for the model, the gate still identifies the real
    /// program before every step.
    App(String),
}

/// Parse `@agent:` / `@assistant:` / `@file:` / `@session:` /
/// `@Computer` / `@<AppName>` mentions.
/// `@file:`/`@session:` are references (kept in the lead prompt);
/// `@agent:`/`@assistant:` are delegation handoffs (see [`chat`]);
/// `@Computer`/`@App` steer the desktop tools (kept in the text).
/// Pure + unit-tested; never fabricates a target.
#[must_use]
pub fn parse_mentions(text: &str) -> Vec<Mention> {
    let mut out = Vec::new();
    for token in text.split_whitespace() {
        let Some(rest) = token.strip_prefix('@') else {
            continue;
        };
        // `@Computer` (no colon) and `@AppName` come first, so a
        // program called e.g. `notepad` works like ChatGPT's.
        if rest.eq_ignore_ascii_case("Computer") {
            out.push(Mention::Computer);
            continue;
        }
        if let Some((kind, value)) = rest.split_once(':') {
            let value = value.trim_matches(|c: char| {
                !c.is_alphanumeric() && c != '_' && c != '-' && c != '.' && c != '/'
            });
            if value.is_empty() {
                let _ = kind;
                continue;
            }
            match kind {
                "agent" => out.push(Mention::Agent(value.to_owned())),
                "assistant" => out.push(Mention::Assistant(value.to_owned())),
                "file" => out.push(Mention::File(value.to_owned())),
                "session" => out.push(Mention::Session(value.to_owned())),
                // `@app:<name>` is the same hint in colon form.
                "app" => out.push(Mention::App(value.to_owned())),
                _ => {}
            }
            continue;
        }
        // `@AppName` without a colon: a single word, at most 40
        // characters, no punctuation beyond `-_.`.
        let name =
            rest.trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.');
        if !name.is_empty()
            && name.chars().count() <= 40
            && !matches!(
                name.to_ascii_lowercase().as_str(),
                "agent" | "assistant" | "file" | "session" | "app" | "commit"
            )
        {
            out.push(Mention::App(name.to_owned()));
        }
    }
    out
}

/// `GET /api/agents` — probed catalog (installed + found path).
pub(crate) async fn list_agents() -> Json<serde_json::Value> {
    let catalog = probe_catalog();
    Json(serde_json::json!({
        "agents": catalog.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
    }))
}

/// `GET /api/mentions` — the 5 Codeg mention tabs as data (Agents,
/// Assistants, Files, Sessions, Commits). Files come from the
/// workspace top-level listing (cwd-confined by construction: only
/// names under the server cwd, `.git` skipped); Commits from
/// `git log` when the cwd is a git worktree (honest empty otherwise).
pub(crate) async fn list_mentions(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let agents = probe_catalog();
    let assistants = state.assistants.list();
    let sessions = state.store.list().unwrap_or_default();
    let files = list_workspace_files(&state.cwd);
    let commits = list_recent_commits(&state.cwd);
    let skills: Vec<String> = state
        .skills_dir
        .as_deref()
        .filter(|d| d.is_dir())
        .and_then(|d| primecortex_skills::SkillRegistry::load_dir(d).ok())
        .map(|r| r.names())
        .unwrap_or_default();
    Json(serde_json::json!({
        "tabs": {
            "agents": agents.iter().map(|e| e.to_json()).collect::<Vec<_>>(),
            "assistants": assistants.iter().map(|a| a.to_json()).collect::<Vec<_>>(),
            "files": files,
            "skills": skills,
            "sessions": sessions.iter().map(|s| serde_json::json!({
                "id": s.id.to_string(),
                "title": s.title,
                "provider": s.provider,
                "model": s.model,
            })).collect::<Vec<_>>(),
            "commits": commits,
            // `@Computer` and `@AppName` (Computer Use parity):
            // fixed hint entries, always present on desktop.
            "computer": [
                { "id": "computer", "value": "@Computer" },
            ],
            "apps": [
                { "id": "notepad", "value": "@Notepad" },
                { "id": "calculator", "value": "@Calculator" },
                { "id": "paint", "value": "@Paint" },
                { "id": "chrome", "value": "@Chrome" },
                { "id": "excel", "value": "@Excel" },
                { "id": "word", "value": "@Word" },
            ],
        },
    }))
}

/// Top-level workspace file names (references for `@file:` mentions).
pub(crate) fn list_workspace_files(cwd: &str) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cwd) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" { None } else { Some(name) }
        })
        .collect();
    names.sort();
    names.truncate(200);
    names
}

/// Recent commit subjects via `git log` (argv-only, read-only).
/// Empty when `git` or the worktree is absent — never faked.
pub(crate) fn list_recent_commits(cwd: &str) -> Vec<serde_json::Value> {
    let output = std::process::Command::new("git")
        .args(["-C", cwd, "log", "--oneline", "-20"])
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (sha, subject) = line.split_once(' ')?;
            Some(serde_json::json!({"sha": sha, "subject": subject}))
        })
        .collect()
}

/// `GET /api/delegations` — all task cards, newest first.
pub(crate) async fn list_delegations(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let all = state.delegations.list().await;
    Json(serde_json::json!({
        "delegations": all.iter().map(|d| d.to_json()).collect::<Vec<_>>(),
    }))
}

/// `GET /api/delegations/{id}` — one task card (poll target).
pub(crate) async fn get_delegation(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    match state.delegations.get(&id).await {
        Some(d) => Ok(Json(d.to_json())),
        None => Err(err_json(StatusCode::NOT_FOUND, "unknown delegation id")),
    }
}

/// `DELETE /api/delegations/{id}` — cancel a running task card.
pub(crate) async fn cancel_delegation(
    State(state): State<Arc<WebState>>,
    AxPath(id): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if state.delegations.cancel(&id).await {
        Ok(Json(serde_json::json!({"cancelled": true, "id": id})))
    } else {
        Err(err_json(
            StatusCode::NOT_FOUND,
            "unknown or already-finished delegation id",
        ))
    }
}

#[derive(Deserialize)]
pub(crate) struct DelegationBody {
    pub(crate) session_id: String,
    #[serde(default)]
    pub(crate) agent: Option<String>,
    #[serde(default)]
    pub(crate) assistant: Option<String>,
    pub(crate) task: String,
    #[serde(default)]
    pub(crate) depth: Option<u8>,
}

/// `POST /api/delegations` — non-blocking handoff. Returns the
/// running task card immediately (the worker runs spawned); the UI
/// polls `GET /api/delegations/{id}` or follows `delegation_updated`
/// SSE frames. Unknown/uninstalled agents are refused honestly.
pub(crate) async fn create_delegation(
    State(state): State<Arc<WebState>>,
    Json(body): Json<DelegationBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    if body.task.trim().is_empty() {
        return Err(err_json(StatusCode::BAD_REQUEST, "task must not be empty"));
    }
    let (agent_id, assistant) =
        if let Some(name) = body.assistant.as_deref().filter(|n| !n.trim().is_empty()) {
            match state.assistants.get(name) {
                Some(a) => (a.agent_id.clone(), Some(a)),
                None => {
                    return Err(err_json(
                        StatusCode::NOT_FOUND,
                        &format!("unknown assistant {name:?} (see GET /api/assistants)"),
                    ));
                }
            }
        } else if let Some(agent) = body.agent.as_deref().filter(|a| !a.trim().is_empty()) {
            (agent.to_owned(), None)
        } else {
            return Err(err_json(
                StatusCode::BAD_REQUEST,
                "delegation requires `agent` or `assistant`",
            ));
        };
    let depth = body.depth.unwrap_or(state.delegation_depth);
    let delegation = delegation_context(&state, assistant)
        .await
        .map_err(|e| store_err(&e))?;
    let created = primecortex_orchestrate::handoff(
        &delegation,
        &body.session_id,
        &agent_id,
        &body.task,
        depth,
    )
    .await
    .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"delegation": created.to_json()})))
}

/// Build the orchestrate delegation context from web state.
pub(crate) async fn delegation_context(
    state: &Arc<WebState>,
    assistant: Option<PersonalAssistant>,
) -> Result<primecortex_orchestrate::DelegationContext, PrimeCortexError> {
    let (Some(provider), Some(tools)) = (&state.provider, &state.tools) else {
        return Err(PrimeCortexError::Unsupported(
            "delegation runtime is not wired on this server (no provider/tools attached)"
                .to_owned(),
        ));
    };
    Ok(primecortex_orchestrate::DelegationContext {
        hub: state.delegations.clone(),
        catalog: probe_catalog(),
        provider: provider.clone(),
        tools: tools.clone(),
        cfg: state.agent_cfg.clone(),
        cwd: state.cwd.clone(),
        max_depth: state.delegation_depth,
        assistant,
    })
}

/// `GET /api/assistants` — Personal Assistants.
pub(crate) async fn list_assistants(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "assistants": state.assistants.list().iter().map(|a| a.to_json()).collect::<Vec<_>>(),
    }))
}

#[derive(Deserialize)]
pub(crate) struct AssistantBody {
    pub(crate) name: String,
    pub(crate) agent_id: String,
    #[serde(default)]
    pub(crate) options: Option<HashMap<String, String>>,
    #[serde(default)]
    pub(crate) standing_instructions: Option<String>,
}

/// `POST /api/assistants` — create/replace a Personal Assistant.
pub(crate) async fn upsert_assistant(
    State(state): State<Arc<WebState>>,
    Json(body): Json<AssistantBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let assistant = PersonalAssistant {
        name: body.name,
        agent_id: body.agent_id,
        options: body.options.unwrap_or_default(),
        standing_instructions: body.standing_instructions.unwrap_or_default(),
    };
    state
        .assistants
        .upsert(assistant.clone())
        .map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"assistant": assistant.to_json()})))
}

/// `DELETE /api/assistants/{name}` — remove one assistant.
pub(crate) async fn delete_assistant(
    State(state): State<Arc<WebState>>,
    AxPath(name): AxPath<String>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    state.assistants.delete(&name).map_err(|e| store_err(&e))?;
    Ok(Json(serde_json::json!({"deleted": name})))
}

/// `GET /api/background` — live background-work counter for the UI.
pub(crate) async fn background_status(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let (delegations, turns) = state.background_counts().await;
    Json(serde_json::json!({
        "running_delegations": delegations,
        "running_turns": turns,
        "total": delegations + turns,
    }))
}
