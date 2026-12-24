//! Learning in the app: which model does it, and reading old chats.
//!
//! New chats are learned from after every turn (see
//! `primecortex_core::experience`). Chats from before that are read once,
//! when the person asks for it, because each costs a model call.

use super::*;
use primecortex_provider::catalog::{ProvidersConfig, build_provider_for_wire};
use primecortex_provider::oauth::OAuthTokenStore;
use std::collections::HashSet;
use std::path::Path;

/// Ids of the chats that were learned from.
const READ_FILE: &str = "learned-chats.json";
/// Chats per run; the newest first.
const MAX_CHATS: usize = 40;
/// So many failures in a row end a run: the model is not reachable.
const MAX_FAILURES: usize = 3;

/// The file is read and written by turns and by a run.
static READ_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// State of a run, shown on the memory page.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CatchUp {
    pub running: bool,
    pub done: usize,
    pub total: usize,
    /// New entries.
    pub learned: usize,
    pub error: String,
}

/// The model that is selected in the app.
pub(super) fn selected_provider(dir: &Path) -> Option<Arc<dyn Provider>> {
    let r = ProvidersConfig::load(dir).ok()?.resolve_active_any(None)?;
    let key = if r.api_key.is_empty() {
        let tokens = OAuthTokenStore::load(dir).unwrap_or_default();
        tokens
            .get(&r.id)
            .map(|t| t.access_token.clone())
            .unwrap_or_default()
    } else {
        r.api_key.clone()
    };
    Some(build_provider_for_wire(
        &r.id,
        r.wire,
        key,
        r.base_url,
        r.model,
        r.region.as_deref(),
    ))
}

fn read_chats(dir: &Path) -> HashSet<String> {
    std::fs::read(dir.join(READ_FILE))
        .ok()
        .and_then(|raw| serde_json::from_slice(&raw).ok())
        .unwrap_or_default()
}

/// Remember that nothing is left to learn from this chat's past.
pub(super) fn mark_read(dir: &Path, chat: &str) {
    let _lock = READ_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut all = read_chats(dir);
    if !all.insert(chat.to_owned()) {
        return;
    }
    let target = dir.join(READ_FILE);
    let part = dir.join(format!("{READ_FILE}.part"));
    let saved = serde_json::to_vec(&all)
        .map_err(std::io::Error::other)
        .and_then(|raw| std::fs::write(&part, raw))
        .and_then(|()| std::fs::rename(&part, &target));
    if let Err(e) = saved {
        tracing::warn!("learned chats not saved: {e}");
    }
}

/// Chats nothing was learned from yet, the newest first.
fn unread_chats(state: &WebState) -> Vec<SessionId> {
    let read = state
        .data_dir
        .as_deref()
        .map(read_chats)
        .unwrap_or_default();
    let mut chats = state.store.list_with_parent().unwrap_or_default();
    chats.retain(|(s, parent)| parent.is_none() && !read.contains(&s.id.to_string()));
    chats.sort_by_key(|(s, _)| std::cmp::Reverse(s.updated_at));
    chats.into_iter().map(|(s, _)| s.id).collect()
}

fn progress(state: &WebState) -> std::sync::MutexGuard<'_, CatchUp> {
    state
        .catch_up
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `GET /api/memory/learn`
pub(crate) async fn learning_status(State(state): State<Arc<WebState>>) -> Json<serde_json::Value> {
    let run = progress(&state).clone();
    let enabled = state
        .data_dir
        .as_deref()
        .is_none_or(|dir| settings_api::AppSettings::load(dir).learn_from_chats)
        && state.agent_cfg.profile_store.is_some();
    Json(serde_json::json!({
        "run": run,
        "enabled": enabled,
        "unread": unread_chats(&state).len(),
    }))
}

/// `POST /api/memory/learn`: read the chats from before.
pub(crate) async fn learn_from_old_chats(
    State(state): State<Arc<WebState>>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let missing = |what| err_json(StatusCode::CONFLICT, what);
    let memory = state.memory.clone().ok_or_else(|| missing("no memory"))?;
    let dir = state.data_dir.clone().ok_or_else(|| missing("no data"))?;
    let provider = selected_provider(&dir).ok_or_else(|| missing("no model is connected"))?;
    let mut chats = unread_chats(&state);
    // A chat that is working now is read next time.
    let running = state.running_turns.lock().await.clone();
    chats.retain(|id| !running.contains(id));
    chats.truncate(MAX_CHATS);
    {
        let mut run = progress(&state);
        if run.running {
            return Ok(Json(serde_json::json!({ "run": run.clone() })));
        }
        *run = CatchUp {
            running: true,
            total: chats.len(),
            ..CatchUp::default()
        };
    }
    let task = Arc::clone(&state);
    tokio::spawn(async move {
        // Also when a chat makes the task panic.
        struct Finish(Arc<WebState>);
        impl Drop for Finish {
            fn drop(&mut self) {
                progress(&self.0).running = false;
            }
        }
        let finish = Finish(task);
        let mut failures = 0;
        for id in chats {
            let history = finish.0.store.load(id).map(|(_, m)| m).unwrap_or_default();
            let new = if primecortex_core::experience::chat_teaches(&history) {
                let chars = primecortex_core::experience::CHAT_CHARS;
                primecortex_core::experience::learn(&memory, &provider, &history, chars).await
            } else {
                Some(0)
            };
            let mut run = progress(&finish.0);
            run.done += 1;
            if let Some(new) = new {
                failures = 0;
                run.learned += new;
                drop(run);
                mark_read(&dir, &id.to_string());
            } else {
                failures += 1;
                if failures == MAX_FAILURES {
                    run.error = "the model does not answer".to_owned();
                    break;
                }
            }
        }
    });
    let run = progress(&state).clone();
    Ok(Json(serde_json::json!({ "run": run })))
}

/// What the agent is told about its own memory.
pub(super) const fn prompt(learns: bool) -> &'static str {
    if learns {
        "\n- You learn by yourself: after each turn, what matters later is stored in your memory \
         (who the person is, what they work on, how they want things done, which way worked). \
         Never ask them to tell you what to save. Asked what you know or have learned, call \
         `memory.recall` with an empty query and answer from it; old chats are not the memory.\
         \n- What only the person can know (who they are, what they own, like or cannot tolerate, \
         their dates, people and employer) is in your memory or in old chats, nowhere else. Search \
         each once. If it is missing, say so and ask, or go on without it and name what you \
         assumed. Do not comb through the computer, the browser or other apps for it. This is only \
         about the person: when a command or a file fails, find the cause yourself."
    } else {
        "\n- The person has switched learning from chats off (Settings, Agent). Your memory only \
         has what was stored before or what they ask you to store."
    }
}

#[cfg(test)]
#[path = "learning_tests.rs"]
mod tests;
