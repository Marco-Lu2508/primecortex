//! Which model runs a live call, and what happens when it fails.
//!
//! Gemini Live, OpenAI Realtime and every ordinary chat model offer the
//! same session here, so calls and desktop control work with each of
//! them. "Automatic" tries the connected live models first and falls
//! back to the active chat model. A backend the user picked is never
//! replaced: their screen must not go to a company they did not choose.

use super::WebState;
use super::live::{resolve_gemini_api_live_backend, resolve_vertex_live_backend};
use primecortex_provider::catalog::{ProvidersConfig, find_provider};
use primecortex_provider::gemini_duplex::{
    GeminiDuplexConfig, connect_gemini_duplex, is_duplex_model,
};
use primecortex_provider::gemini_live::{
    DEFAULT_GEMINI_API_LIVE_MODEL, DEFAULT_VERTEX_LIVE_MODEL, GEMINI_API_LIVE_MODELS,
    GeminiLiveBackend, GeminiLiveConfig, GeminiLiveSession, LiveServerEvent, VadSensitivity,
    is_live_capable_model, is_live_conversation_model, sort_live_models,
};
use primecortex_provider::live_session::{LiveSender, LiveSession};
use primecortex_provider::live_standard::{StandardLiveConfig, start_standard_live};
use primecortex_provider::models_dev::{ModelsDevCatalog, resolve_model_info};
use primecortex_provider::openai_realtime::{
    DEFAULT_OPENAI_REALTIME_BASE, DEFAULT_OPENAI_REALTIME_MODEL, OpenAiRealtimeConfig,
    connect_openai_realtime, is_openai_realtime_model, realtime_voice,
};
use primecortex_types::ToolDefinition;
use std::sync::Arc;
use std::time::Duration;

const READY_TIMEOUT: Duration = Duration::from_secs(25);
const SPOKEN_STYLE: &str = "Your answers are read aloud: one or two short sentences, no Markdown, \
    no lists. When you act, act first and report briefly when you are done.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Vertex,
    GeminiApi,
    OpenAi,
    /// Any chat model, driven step by step.
    Standard,
}

impl Kind {
    const LIVE: [Self; 3] = [Self::Vertex, Self::GeminiApi, Self::OpenAi];

    /// `None` means automatic.
    fn parse(raw: Option<&str>) -> Result<Option<Self>, String> {
        match raw.unwrap_or("auto").trim().to_ascii_lowercase().as_str() {
            "" | "auto" => Ok(None),
            "vertex" => Ok(Some(Self::Vertex)),
            "gemini" | "gemini_api" => Ok(Some(Self::GeminiApi)),
            "openai" => Ok(Some(Self::OpenAi)),
            "standard" => Ok(Some(Self::Standard)),
            other => Err(format!("unknown call backend {other:?}")),
        }
    }

    pub(super) fn id(self) -> &'static str {
        match self {
            Self::Vertex => "vertex",
            Self::GeminiApi => "gemini_api",
            Self::OpenAi => "openai",
            Self::Standard => "standard",
        }
    }

    /// Whether `model` can run on this backend.
    fn fits(self, model: &str) -> bool {
        match self {
            // Google offers Duplex only with an API key.
            Self::Vertex => is_live_capable_model(model) && !is_duplex_model(model),
            Self::GeminiApi => is_live_capable_model(model),
            Self::OpenAi => is_openai_realtime_model(model),
            Self::Standard => !is_live_capable_model(model) && !is_openai_realtime_model(model),
        }
    }

    pub(super) fn connected(self, state: &WebState) -> bool {
        match self {
            Self::Vertex => resolve_vertex_live_backend(state, None, None).is_ok(),
            Self::GeminiApi => resolve_gemini_api_live_backend(state).is_ok(),
            Self::OpenAi => openai_endpoint(state).is_some(),
            Self::Standard => standard_model(state).is_some(),
        }
    }
}

pub(super) struct CallRequest {
    pub backend: Option<String>,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub location: Option<String>,
    pub project_id: Option<String>,
    pub vad_start: Option<String>,
    pub vad_end: Option<String>,
    pub silence_ms: u32,
    pub system: String,
    pub tools: Vec<ToolDefinition>,
    pub needs_vision: bool,
    /// Loopback address of a test server for Gemini.
    pub ws_url_override: Option<String>,
}

pub(super) struct Call {
    pub session: LiveSession,
    pub kind: Kind,
    pub model: String,
    pub voice: String,
    /// What the user should know, for example a fallback.
    pub notices: Vec<String>,
}

/// Backends to try in order, with the user's model where it fits.
fn plan(
    backend: Option<Kind>,
    model: Option<&str>,
    connected: impl Fn(Kind) -> bool,
) -> Vec<(Kind, Option<String>)> {
    let fitting = |k: Kind| model.filter(|m| k.fits(m)).map(ToOwned::to_owned);
    if let Some(kind) = backend {
        return vec![(kind, fitting(kind))];
    }
    let mut order: Vec<(Kind, Option<String>)> = Kind::LIVE
        .into_iter()
        .chain([Kind::Standard])
        .filter(|k| connected(*k))
        .map(|k| (k, fitting(k)))
        .collect();
    // Stable: backends for the chosen model come first.
    order.sort_by_key(|(_, m)| m.is_none());
    order
}

/// Open the first backend that works.
pub(super) async fn open_call(state: &WebState, req: CallRequest) -> Result<Call, String> {
    let backend = Kind::parse(req.backend.as_deref())?;
    let model = req
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty());
    let mut failures = Vec::new();
    let mut order = plan(backend, model, |k| k.connected(state));
    // Google's two services do not have the same models: first the one
    // that is known to have the chosen one. Otherwise the order stays.
    order.sort_by_key(|(k, m)| {
        !m.as_ref()
            .is_some_and(|m| live_models(state, *k).contains(m))
    });
    for (kind, model) in order {
        let opened = match connect(state, kind, model, &req).await {
            Ok((mut session, model, voice)) => match wait_ready(&mut session).await {
                Ok(notices) => Ok((session, model, voice, notices)),
                Err(e) => Err(format!("{model}: {e}")),
            },
            Err(e) => Err(format!("{}: {e}", kind.id())),
        };
        match opened {
            Ok((session, model, voice, mut notices)) => {
                if !failures.is_empty() {
                    notices.insert(0, format!("{} → {model}", failures.join("; ")));
                }
                return Ok(Call {
                    session,
                    kind,
                    model,
                    voice,
                    notices,
                });
            }
            Err(e) => {
                tracing::warn!("live call backend failed: {e}");
                failures.push(e);
            }
        }
    }
    if failures.is_empty() {
        return Err("no model is connected; add a provider first".to_owned());
    }
    Err(failures.join("; "))
}

/// Errors in the settings only show up after connecting.
async fn wait_ready(session: &mut LiveSession) -> Result<Vec<String>, String> {
    let mut notices = Vec::new();
    tokio::time::timeout(READY_TIMEOUT, async {
        loop {
            match session.events.recv().await {
                Some(Ok(LiveServerEvent::SetupComplete)) => return Ok(()),
                Some(Ok(LiveServerEvent::Notice(n))) => notices.push(n),
                Some(Ok(_)) => {}
                Some(Err(e)) => return Err(e.to_string()),
                None => return Err("the connection was closed".to_owned()),
            }
        }
    })
    .await
    .unwrap_or_else(|_| Err("no answer".to_owned()))?;
    Ok(notices)
}

async fn connect(
    state: &WebState,
    kind: Kind,
    model: Option<String>,
    req: &CallRequest,
) -> Result<(LiveSession, String, String), String> {
    let model = model
        // Tasks for desktop control are also typed or come from a chat.
        .filter(|m| !(req.needs_vision && is_duplex_model(m)))
        .or_else(|| default_model(state, kind))
        .ok_or("no model is connected")?;
    let voice = req
        .voice
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("Puck");
    match kind {
        Kind::Vertex | Kind::GeminiApi => {
            let backend = if kind == Kind::Vertex {
                resolve_vertex_live_backend(
                    state,
                    req.project_id.as_deref(),
                    req.location.as_deref(),
                )?
            } else {
                resolve_gemini_api_live_backend(state)?
            };
            // Voices of the other API are not known here.
            let voice = primecortex_provider::gemini_live::GEMINI_LIVE_VOICES
                .iter()
                .find(|v| v.eq_ignore_ascii_case(voice))
                .map_or("Puck", |v| v);
            if is_duplex_model(&model)
                && let GeminiLiveBackend::GeminiApi { api_key } = &backend
            {
                let session = connect_gemini_duplex(GeminiDuplexConfig {
                    api_key: api_key.clone(),
                    model: model.clone(),
                    voice: voice.to_owned(),
                    system_instruction: req.system.clone(),
                    tools: req.tools.clone(),
                    base_override: req.ws_url_override.as_deref().and_then(http_origin),
                })
                .await
                .map_err(|e| e.to_string())?;
                return Ok((session, model, voice.to_owned()));
            }
            let vad =
                |v: &Option<String>| VadSensitivity::from_str_lossy(v.as_deref().unwrap_or("high"));
            let session = GeminiLiveSession::connect(GeminiLiveConfig {
                backend,
                model: model.clone(),
                voice: voice.to_owned(),
                system_instruction: req.system.clone(),
                vad_start_sensitivity: vad(&req.vad_start),
                vad_end_sensitivity: vad(&req.vad_end),
                vad_silence_duration_ms: req.silence_ms,
                enable_input_transcription: true,
                enable_output_transcription: true,
                tools: req.tools.clone(),
                ws_url_override: req.ws_url_override.clone(),
            })
            .await
            .map_err(|e| e.to_string())?;
            let session = LiveSession {
                sender: LiveSender::Gemini(session.sender),
                events: session.events,
            };
            Ok((session, model, voice.to_owned()))
        }
        Kind::OpenAi => {
            let (api_key, base_url) =
                openai_endpoint(state).ok_or("the OpenAI API key is missing")?;
            let voice = realtime_voice(voice);
            let session = connect_openai_realtime(OpenAiRealtimeConfig {
                base_url,
                api_key,
                model: model.clone(),
                voice: voice.to_owned(),
                system_instruction: req.system.clone(),
                silence_ms: req.silence_ms,
                tools: req.tools.clone(),
                airgap: primecortex_provider::airgap::AirGapPolicy {
                    enabled: std::env::var("PRIMECORTEX_AIR_GAPPED")
                        .is_ok_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes")),
                },
            })
            .await
            .map_err(|e| e.to_string())?;
            Ok((session, model, voice.to_owned()))
        }
        Kind::Standard => {
            let session = connect_standard(state, &model, req)?;
            Ok((session, model, String::new()))
        }
    }
}

/// `http://host:port` of a `ws://` address.
fn http_origin(ws: &str) -> Option<String> {
    let host = ws.strip_prefix("ws://")?.split('/').next()?;
    Some(format!("http://{host}"))
}

fn connect_standard(
    state: &WebState,
    model: &str,
    req: &CallRequest,
) -> Result<LiveSession, String> {
    let dir = state
        .data_dir
        .as_deref()
        .ok_or("no chat model is connected")?;
    let cfg = ProvidersConfig::load(dir).map_err(|e| e.to_string())?;
    let r = cfg
        .resolve_active_any(Some(model))
        .ok_or("no chat model is connected")?;
    let catalog = ModelsDevCatalog::load_cached(dir);
    let info = resolve_model_info(Some(&catalog), &r.id, &r.model);
    let known = catalog.find_model(&r.id, &r.model).is_some();
    if known && !info.tool_call {
        return Err("this model cannot use tools".to_owned());
    }
    if known && req.needs_vision && !info.attachment {
        return Err("this model cannot see images, which desktop control needs".to_owned());
    }
    let api_key = if r.api_key.is_empty() {
        primecortex_provider::oauth::OAuthTokenStore::load(dir)
            .unwrap_or_default()
            .get(&r.id)
            .map(|t| t.access_token.clone())
            .unwrap_or_default()
    } else {
        r.api_key.clone()
    };
    let provider = primecortex_provider::catalog::build_provider_for_wire(
        &r.id,
        r.wire,
        api_key,
        r.base_url,
        r.model,
        r.region.as_deref(),
    );
    Ok(start_standard_live(StandardLiveConfig {
        provider,
        system_instruction: format!("{}\n\n{SPOKEN_STYLE}", req.system),
        // A call needs quick answers.
        reasoning_effort: info.reasoning.clamp_level("low").unwrap_or_default(),
        tools: req.tools.clone(),
        transcribe: Some(Arc::new(|wav| {
            Box::pin(async move {
                primecortex_tools::builtins::media_suite::transcribe_cloud_stt(
                    &wav,
                    "audio/wav",
                    None,
                    None,
                )
                .await
                .map(|(text, _, _)| text)
            })
        })),
        silence_ms: req.silence_ms,
        needs_vision: req.needs_vision,
    }))
}

/// Active chat model.
pub(super) fn standard_model(state: &WebState) -> Option<String> {
    let cfg = ProvidersConfig::load(state.data_dir.as_deref()?).ok()?;
    cfg.resolve_active_any(None)
        .map(|r| r.model)
        .filter(|m| !m.trim().is_empty())
}

/// Key and WebSocket address, from the saved provider or the
/// environment.
fn openai_endpoint(state: &WebState) -> Option<(String, String)> {
    let cfg = state
        .data_dir
        .as_deref()
        .and_then(|dir| ProvidersConfig::load(dir).ok())
        .unwrap_or_default();
    let spec = find_provider("openai")?;
    let key = cfg.effective_key(spec)?;
    let base = cfg.effective_base_url(spec);
    let base = base.trim().trim_end_matches('/');
    let ws = match base.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}/realtime"),
        Some(("http", rest)) => format!("ws://{rest}/realtime"),
        _ => DEFAULT_OPENAI_REALTIME_BASE.to_owned(),
    };
    Some((key, ws))
}

/// Known models of a live backend; the user's own setting comes first.
pub(super) fn live_models(state: &WebState, kind: Kind) -> Vec<String> {
    let dir = state.data_dir.as_deref();
    let media = dir
        .map(primecortex_tools::builtins::media_suite::MediaModelsConfig::load)
        .unwrap_or_default();
    let (providers, env, setting, default): (&[&str], _, _, _) = match kind {
        Kind::Vertex => (
            &["google-vertex", "vertex"],
            "PRIMECORTEX_LIVE_VERTEX_MODEL",
            media.live_vertex_model,
            DEFAULT_VERTEX_LIVE_MODEL,
        ),
        Kind::GeminiApi => (
            &["google"],
            "PRIMECORTEX_LIVE_GEMINI_MODEL",
            media.live_gemini_model,
            DEFAULT_GEMINI_API_LIVE_MODEL,
        ),
        Kind::OpenAi => (
            &["openai"],
            "PRIMECORTEX_LIVE_OPENAI_MODEL",
            None,
            DEFAULT_OPENAI_REALTIME_MODEL,
        ),
        Kind::Standard => return standard_model(state).into_iter().collect(),
    };
    let discovered = dir.map(super::load_discovered_models).unwrap_or_default();
    let catalog = dir.map(ModelsDevCatalog::load_cached).unwrap_or_default();
    let mut found: Vec<String> = Vec::new();
    for id in providers {
        found.extend(discovered.get(*id).into_iter().flatten().cloned());
        let models = catalog.providers.get(*id).map(|p| p.models.as_slice());
        found.extend(models.unwrap_or_default().iter().map(|m| m.id.clone()));
    }
    found.retain(|m| kind.fits(m));
    if kind == Kind::GeminiApi {
        found.extend(GEMINI_API_LIVE_MODELS.iter().map(|m| (*m).to_owned()));
    }
    if matches!(kind, Kind::Vertex | Kind::GeminiApi) {
        found.retain(|m| is_live_conversation_model(m));
        sort_live_models(&mut found);
    }
    let own = std::env::var(env).ok().into_iter().chain(setting);
    let mut out: Vec<String> = own
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty())
        .collect();
    if found.is_empty() || found.iter().any(|m| m == default) {
        out.push(default.to_owned());
    }
    out.extend(found);
    let mut seen = std::collections::HashSet::new();
    out.retain(|m| seen.insert(m.clone()));
    out
}

fn default_model(state: &WebState, kind: Kind) -> Option<String> {
    live_models(state, kind).into_iter().next()
}

#[cfg(test)]
#[path = "live_backend_tests.rs"]
mod tests;
