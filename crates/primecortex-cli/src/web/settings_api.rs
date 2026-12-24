//! Comprehensive central Settings API (`GET /api/settings`, `POST /api/settings`, `POST /api/settings/reset`)
//! persisted atomically (`0o600` on Unix) under `<data_dir>/app-settings.json`.
//!
//! Synchronizes seamlessly with:
//! - `ApprovalHub` (`approval_mode`)
//! - `MediaModelsConfig` (`<data_dir>/media-models.json`)
//! - `ProactiveStore` (`proactive_enabled`, `proactive_interval_secs`, `proactive_daily_token_budget`)
//! - Gemini Live 1-Click Call defaults (backend, model, voice, VAD, barge-in, auto-transcript, FPS)
//! - UI / Theme / Accent / Font scale / Thinking & Tool-Group display / TTS auto-speak
//! - Agent guardrails / System prompt appendix / Live-Terminal auto-awareness / Browser & Terminal tuning

use super::{ApprovalMode, PeerAddr, WebState, err_json};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use primecortex_tools::builtins::media_suite::MediaModelsConfig;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;

pub const APP_SETTINGS_FILE: &str = "app-settings.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AppSettings {
    // ---- 1. Oberfläche & Chat ----
    /// Theme mode: `"dark"` | `"light"` | `"system"` (System picks the
    /// default preset for the OS scheme). Kept under the legacy field
    /// name `theme`; mirrored into `theme_mode` on save.
    pub theme: String,
    /// Theme mode mirror (`"dark"` | `"light"` | `"system"`).
    #[serde(default)]
    pub theme_mode: String,
    /// Theme preset slug (`copper-graphite`, `paper-light`,
    /// `tokyo-night`, `catppuccin-mocha`, `gruvbox-dark`,
    /// `monochrome`); empty means the default preset for the mode.
    #[serde(default)]
    pub theme_preset: String,
    /// Accent override: `""` (theme default) | `"emerald"` |
    /// `"cobalt"` | `"violet"` | `"rose"`. Legacy `"amber"` (the old
    /// single-valued default override) migrates to `""` on load.
    pub accent_color: String,
    /// `"compact"` | `"normal"` | `"comfortable"`
    pub font_scale: String,
    /// UI font choice (`""` = theme default, `"system"`, `"inter"`).
    #[serde(default)]
    pub ui_font: String,
    /// Code/mono font choice (`""` = theme default, `"system"`, `"jetbrains"`).
    #[serde(default)]
    pub code_font: String,
    /// Own background colour, `#rrggbb` (`""` = the theme's).
    #[serde(default)]
    pub theme_background: String,
    /// Own text colour, `#rrggbb` (`""` = the theme's).
    #[serde(default)]
    pub theme_foreground: String,
    pub show_thinking_collapsed: bool,
    pub compact_tool_groups: bool,
    pub auto_scroll_chat: bool,
    pub send_on_enter: bool,
    pub auto_tts_replies: bool,
    pub sound_notifications: bool,

    // ---- 2. Live-Anruf (1-Klick-Defaults) ----
    /// When true, clicking the phone button immediately starts the call using the saved defaults.
    pub live_one_click_start: bool,
    /// `"auto"` | `"vertex"` | `"gemini_api"`
    pub live_backend: String,
    /// Optional explicit Live model ID (empty = auto from dynamic models.dev / live discovery).
    pub live_model: String,
    /// Preferred voice (`Puck`, `Charon`, `Kore`, `Fenrir`, `Aoede`, `Zephyr`, `Leda`, `Orus`).
    pub live_voice: String,
    /// `"fast"` (high/450ms) | `"balanced"` (high/650ms) | `"calm"` (low/800ms)
    pub live_vad_profile: String,
    pub live_barge_in: bool,
    pub live_auto_transcript_to_chat: bool,
    /// Video/Screen-share frame rate in frames per second (`0.5` | `1.0` | `2.0`).
    pub live_video_fps: f32,
    /// Pointer travel time during desktop control, in milliseconds.
    pub skydive_pointer_ms: u32,
    /// The user's own rules for desktop control.
    pub skydive_instructions: String,
    /// Keyboard shortcut that starts or ends desktop control, e.g.
    /// `ctrl+shift+space`. Empty means the default.
    #[serde(default)]
    pub skydive_hotkey: String,
    /// Keep the keyboard focus in the bar while controlling.
    #[serde(default)]
    pub skydive_keep_focus: bool,
    /// Memory the live call may carry between calls (transcripts of
    /// the last call). Reset from Settings.
    #[serde(default)]
    pub skydive_memory: String,

    // ---- 3. Agent, Sicherheit & Verhalten ----
    /// `"ask"` | `"auto_edits"` | `"full_auto"`
    pub approval_mode: String,
    /// `"minimal"` | `"low"` | `"medium"` | `"high"` | `"max"`
    pub default_reasoning_effort: String,
    pub max_steps_per_turn: usize,
    /// Optional personal system-prompt instructions appended to every turn.
    pub system_prompt_append: String,
    /// When true, the agent is automatically informed of open shared web PTY terminals (0 tokens if none open).
    pub share_web_terminal_with_agent: bool,
    /// Keep what helps later from every chat turn (one more model call).
    pub learn_from_chats: bool,

    // ---- 4. Browser-Agent & Vision ----
    pub browser_jpeg_quality: u8,
    pub browser_visual_diff_skip: bool,
    pub browser_smart_wait_settle_ms: u64,

    // ---- 5. Medien- & Sprach-Modelle (dynamische Overrides) ----
    pub video_model: String,
    pub veo_model: String,
    pub image_model: String,
    pub azure_image_model: String,
    pub music_model: String,
    pub tts_model: String,
    pub azure_tts_model: String,
    pub tts_voice: String,
    pub stt_model: String,
    pub azure_stt_model: String,
    pub live_vertex_model: String,
    pub live_gemini_model: String,

    // ---- 6. Terminal (PTY) ----
    pub terminal_font_size: f32,
    pub terminal_scrollback_kb: u32,
    pub terminal_preferred_shell: String,

    // ---- 7. Proaktiver Always-On Agent (Opt-In) ----
    pub proactive_enabled: bool,
    pub proactive_interval_secs: u64,
    pub proactive_daily_token_budget: u64,

    // ---- 8. Katalog & Sync ----
    pub auto_sync_models_dev: bool,

    // ---- 9. Desktop shell (Appshots, pop-out, notifications) ----
    /// Appshot destination: `automatic` | `current` | `new`.
    pub appshot_destination: String,
    /// Appshot hotkey: `alt_alt` | `ctrl_alt_space` | `off`.
    pub appshot_hotkey: String,
    /// Notification mode: `always` | `background` | `never`.
    pub notification_mode: String,
    /// Whether the pop-out chat window stays on top.
    pub popout_always_on_top: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            theme: "dark".to_owned(),
            theme_mode: "dark".to_owned(),
            theme_preset: "copper-graphite".to_owned(),
            accent_color: String::new(),
            font_scale: "normal".to_owned(),
            ui_font: String::new(),
            code_font: String::new(),
            theme_background: String::new(),
            theme_foreground: String::new(),
            show_thinking_collapsed: true,
            compact_tool_groups: true,
            auto_scroll_chat: true,
            send_on_enter: true,
            auto_tts_replies: false,
            sound_notifications: true,

            live_one_click_start: true,
            live_backend: "auto".to_owned(),
            live_model: String::new(),
            live_voice: "Puck".to_owned(),
            live_vad_profile: "fast".to_owned(),
            live_barge_in: true,
            live_auto_transcript_to_chat: true,
            live_video_fps: 1.0,
            skydive_pointer_ms: 140,
            skydive_instructions: String::new(),
            skydive_hotkey: "ctrl+shift+space".to_owned(),
            skydive_keep_focus: false,
            skydive_memory: String::new(),

            approval_mode: "ask".to_owned(),
            default_reasoning_effort: "high".to_owned(),
            max_steps_per_turn: DEFAULT_MAX_STEPS,
            system_prompt_append: String::new(),
            share_web_terminal_with_agent: true,
            learn_from_chats: true,

            browser_jpeg_quality: 65,
            browser_visual_diff_skip: true,
            browser_smart_wait_settle_ms: 220,

            video_model: String::new(),
            veo_model: String::new(),
            image_model: String::new(),
            azure_image_model: String::new(),
            music_model: String::new(),
            tts_model: String::new(),
            azure_tts_model: String::new(),
            tts_voice: "Puck".to_owned(),
            stt_model: String::new(),
            azure_stt_model: String::new(),
            live_vertex_model: String::new(),
            live_gemini_model: String::new(),

            terminal_font_size: 12.5,
            terminal_scrollback_kb: 64,
            terminal_preferred_shell: String::new(),

            proactive_enabled: false,
            proactive_interval_secs: 900,
            proactive_daily_token_budget: 50_000,

            auto_sync_models_dev: true,
            appshot_destination: "automatic".to_owned(),
            appshot_hotkey: "alt_alt".to_owned(),
            notification_mode: "background".to_owned(),
            popout_always_on_top: true,
        }
    }
}

fn opt_nonempty(s: &str) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_owned())
    }
}

/// Valid theme preset slugs and their schemes (mirrors
/// `js/theme-model.js`; each preset is dark or light).
const THEME_PRESETS: &[(&str, &str)] = &[
    ("copper-graphite", "dark"),
    ("paper-light", "light"),
    ("tokyo-night", "dark"),
    ("catppuccin-mocha", "dark"),
    ("gruvbox-dark", "dark"),
    ("monochrome", "dark"),
];
const ACCENT_COLORS: &[&str] = &["emerald", "cobalt", "violet", "rose"];

fn preset_scheme(slug: &str) -> Option<&'static str> {
    THEME_PRESETS
        .iter()
        .find(|(s, _)| *s == slug)
        .map(|(_, sc)| *sc)
}

fn default_preset_for_mode(mode: &str) -> &'static str {
    // "system" cannot be resolved server-side; the client resolves it
    // against prefers-color-scheme on every apply.
    if mode == "light" {
        "paper-light"
    } else {
        "copper-graphite"
    }
}

/// Normalize the unified theme fields: legacy mode in `theme`, legacy
/// `"amber"` accent (= no override), missing/invalid preset falls back
/// to the mode default, and an explicit preset pulls a non-system
/// mode to its scheme. Applied on load and on every save so the
/// persisted shape is always canonical.
fn normalize_theme_fields(s: &mut AppSettings) {
    let mode_in = if !s.theme_mode.trim().is_empty() {
        s.theme_mode.trim().to_ascii_lowercase()
    } else {
        s.theme.trim().to_ascii_lowercase()
    };
    let mut mode = if ["dark", "light", "system"].contains(&mode_in.as_str()) {
        mode_in
    } else {
        "dark".to_owned()
    };
    let accent_in = s.accent_color.trim().to_ascii_lowercase();
    s.accent_color = if ACCENT_COLORS.contains(&accent_in.as_str()) {
        accent_in
    } else {
        String::new()
    };
    let preset_in = s.theme_preset.trim().to_ascii_lowercase();
    let preset = if preset_scheme(&preset_in).is_some() {
        if mode != "system" {
            mode = preset_scheme(&preset_in).unwrap_or("dark").to_owned();
        }
        preset_in
    } else {
        default_preset_for_mode(&mode).to_owned()
    };
    s.theme = mode.clone();
    s.theme_mode = mode;
    s.theme_preset = preset;
    for colour in [&mut s.theme_background, &mut s.theme_foreground] {
        let hex = colour
            .strip_prefix('#')
            .is_some_and(|c| c.len() == 6 && c.bytes().all(|b| b.is_ascii_hexdigit()));
        if !hex {
            colour.clear();
        }
    }
}

/// Steps per task. Only a backstop: a task ends when it is done, when the
/// person stops it, or when nothing new happens any more.
const DEFAULT_MAX_STEPS: usize = 1_000;

impl AppSettings {
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let mut s = std::fs::read_to_string(data_dir.join(APP_SETTINGS_FILE))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        normalize_theme_fields(&mut s);
        // 25 was the default up to 1.9.0 and got saved with every other
        // setting. It ended long tasks in the middle.
        if s.max_steps_per_turn == 25 {
            s.max_steps_per_turn = DEFAULT_MAX_STEPS;
        }
        s
    }

    pub fn save(&self, data_dir: &Path) -> std::result::Result<(), String> {
        std::fs::create_dir_all(data_dir)
            .map_err(|e| format!("settings mkdir {}: {e}", data_dir.display()))?;
        let path = data_dir.join(APP_SETTINGS_FILE);
        let tmp = path.with_extension(format!("tmp.{}", uuid::Uuid::new_v4()));
        let json = serde_json::to_string_pretty(self).map_err(|e| format!("serialize: {e}"))?;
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

    /// Build a synced [`MediaModelsConfig`] from these central settings.
    #[must_use]
    pub fn to_media_config(&self) -> MediaModelsConfig {
        MediaModelsConfig {
            video_model: opt_nonempty(&self.video_model),
            veo_model: opt_nonempty(&self.veo_model),
            image_model: opt_nonempty(&self.image_model),
            azure_image_model: opt_nonempty(&self.azure_image_model),
            music_model: opt_nonempty(&self.music_model),
            tts_model: opt_nonempty(&self.tts_model),
            azure_tts_model: opt_nonempty(&self.azure_tts_model),
            stt_model: opt_nonempty(&self.stt_model),
            azure_stt_model: opt_nonempty(&self.azure_stt_model),
            live_vertex_model: opt_nonempty(&self.live_vertex_model),
            live_gemini_model: opt_nonempty(&self.live_gemini_model),
        }
    }
}

/// `GET /api/settings` — return unified settings merged with live runtime state (approval mode, media config, proactive store).
pub(super) async fn get_settings_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let mut s = state
        .data_dir
        .as_deref()
        .map(AppSettings::load)
        .unwrap_or_default();

    // Sync live runtime truth
    s.approval_mode = state.approvals.mode().as_str().to_owned();
    let ps = state.proactive.snapshot();
    s.proactive_enabled = ps.enabled;
    s.proactive_interval_secs = ps.interval_secs;
    s.proactive_daily_token_budget = ps.daily_token_budget;

    if let Some(dir) = state.data_dir.as_deref() {
        let mc = MediaModelsConfig::load(dir);
        if s.video_model.is_empty()
            && let Some(v) = mc.video_model
        {
            s.video_model = v;
        }
        if s.image_model.is_empty()
            && let Some(v) = mc.image_model
        {
            s.image_model = v;
        }
        if s.music_model.is_empty()
            && let Some(v) = mc.music_model
        {
            s.music_model = v;
        }
        if s.tts_model.is_empty()
            && let Some(v) = mc.tts_model
        {
            s.tts_model = v;
        }
        if s.stt_model.is_empty()
            && let Some(v) = mc.stt_model
        {
            s.stt_model = v;
        }
        if s.live_vertex_model.is_empty()
            && let Some(v) = mc.live_vertex_model
        {
            s.live_vertex_model = v;
        }
        if s.live_gemini_model.is_empty()
            && let Some(v) = mc.live_gemini_model
        {
            s.live_gemini_model = v;
        }
    }

    Json(serde_json::json!({
        "ok": true,
        "settings": s,
    }))
}

/// `POST /api/settings` — persist unified settings (`0o600`) and apply all live runtime hooks immediately.
/// Setting `approval_mode: full_auto` requires a fresh step-up
/// re-authentication (or `PRIMECORTEX_ALLOW_FULL_AUTO=1`) and is
/// audited; switching modes never force-answers pending approvals.
pub(super) async fn set_settings_handler(
    State(state): State<Arc<WebState>>,
    peer: PeerAddr,
    headers: axum::http::HeaderMap,
    Json(mut body): Json<AppSettings>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    body.browser_jpeg_quality = body.browser_jpeg_quality.clamp(35, 95);
    body.browser_smart_wait_settle_ms = body.browser_smart_wait_settle_ms.clamp(50, 2_000);
    body.max_steps_per_turn = body.max_steps_per_turn.clamp(10, 5_000);
    body.terminal_font_size = body.terminal_font_size.clamp(10.0, 22.0);
    body.terminal_scrollback_kb = body.terminal_scrollback_kb.clamp(16, 1024);
    body.live_video_fps = body.live_video_fps.clamp(0.2, 5.0);
    body.skydive_pointer_ms = body.skydive_pointer_ms.clamp(0, 1_000);
    crate::web::normalize_shell_fields(&mut body);
    if body.skydive_hotkey.trim().is_empty() {
        body.skydive_hotkey = "ctrl+shift+space".to_owned();
    }
    normalize_theme_fields(&mut body);

    // 1. Apply approval mode live (step-up-gated for full_auto)
    let mode = ApprovalMode::from_str_lossy(&body.approval_mode);
    let peer_ip = peer.0;
    if matches!(mode, ApprovalMode::FullAuto)
        && !super::step_up_satisfied(&state, &headers, peer_ip).await
    {
        return Err(super::step_up_required("full_auto"));
    }
    state.approvals.set_mode(mode);
    body.approval_mode = mode.as_str().to_owned();
    let actor = super::current_user_id(&state, &headers, peer_ip)
        .await
        .unwrap_or_else(|| "-".to_owned());
    super::security::audit_web_event(
        &state,
        &format!("approval_mode_{}", mode.as_str()),
        &actor,
        "approval mode changed via settings API",
    );

    // 2. Apply proactive config live
    let _ = state.proactive.update_config(
        Some(body.proactive_enabled),
        Some(body.proactive_interval_secs),
        Some(body.proactive_daily_token_budget),
        None,
    );

    // 3. Persist settings + synced media-models.json + approval-mode.txt
    if let Some(dir) = state.data_dir.as_deref() {
        body.save(dir)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        let _ = body.to_media_config().save(dir);
        let _ = std::fs::write(dir.join("approval-mode.txt"), mode.as_str());
    }

    Ok(Json(serde_json::json!({
        "ok": true,
        "settings": body,
    })))
}

/// Partial theme update (`POST /api/settings/theme`): the single
/// persisted theme state (mode + preset + accent) shared by the
/// sidebar picker and the Settings selects. Only the provided fields
/// change; everything else in `app-settings.json` is preserved.
#[derive(Debug, Deserialize)]
pub struct ThemeUpdateReq {
    #[serde(default)]
    pub theme_mode: Option<String>,
    #[serde(default)]
    pub theme: Option<String>,
    #[serde(default)]
    pub theme_preset: Option<String>,
    #[serde(default)]
    pub accent_color: Option<String>,
    #[serde(default)]
    pub ui_font: Option<String>,
    #[serde(default)]
    pub code_font: Option<String>,
    #[serde(default)]
    pub theme_background: Option<String>,
    #[serde(default)]
    pub theme_foreground: Option<String>,
}

/// `POST /api/settings/theme` — update mode/preset/accent only.
pub(super) async fn set_theme_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<ThemeUpdateReq>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = state.data_dir.as_deref() else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut s = AppSettings::load(dir);
    crate::web::normalize_shell_fields(&mut s);
    if let Some(m) = body.theme_mode.or(body.theme) {
        s.theme_mode = m;
        s.theme = s.theme_mode.clone();
    }
    if let Some(p) = body.theme_preset {
        s.theme_preset = p;
    }
    if let Some(a) = body.accent_color {
        s.accent_color = a;
    }
    if let Some(v) = body.ui_font {
        s.ui_font = v;
    }
    if let Some(v) = body.code_font {
        s.code_font = v;
    }
    if let Some(v) = body.theme_background {
        s.theme_background = v;
    }
    if let Some(v) = body.theme_foreground {
        s.theme_foreground = v;
    }
    normalize_theme_fields(&mut s);
    s.save(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    Ok(Json(serde_json::json!({
        "ok": true,
        "settings": s,
    })))
}

/// `POST /api/settings/reset` — restore factory defaults cleanly,
/// live and persisted (WEB-12): the approval mode returns to
/// `ask` in the hub AND in `approval-mode.txt`, and the proactive
/// config returns to its defaults, matching `set_settings_handler`.
pub(super) async fn reset_settings_handler(
    State(state): State<Arc<WebState>>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let def = AppSettings::default();
    let mode = ApprovalMode::from_str_lossy(&def.approval_mode);
    state.approvals.set_mode(mode);
    let _ = state.proactive.update_config(
        Some(def.proactive_enabled),
        Some(def.proactive_interval_secs),
        Some(def.proactive_daily_token_budget),
        None,
    );
    super::security::audit_web_event(
        &state,
        "settings_reset",
        "-",
        "factory defaults restored via settings reset",
    );
    if let Some(dir) = state.data_dir.as_deref() {
        def.save(dir)
            .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
        let _ = def.to_media_config().save(dir);
        let _ = std::fs::write(dir.join("approval-mode.txt"), mode.as_str());
    }
    Ok(Json(serde_json::json!({
        "ok": true,
        "settings": def,
    })))
}

/// `GET /api/settings/computer-use/apps` — the always-allowed apps.
pub(super) async fn list_allowed_apps_handler(
    State(state): State<Arc<WebState>>,
) -> Json<serde_json::Value> {
    let ids = state
        .data_dir
        .as_deref()
        .map(super::computer_use_policy::AppPolicy::load)
        .map(|p| p.ids().to_vec())
        .unwrap_or_default();
    Json(serde_json::json!({ "ok": true, "apps": ids }))
}

#[derive(Deserialize)]
pub(super) struct RevokeAppBody {
    pub app_id: String,
}

/// `DELETE /api/settings/computer-use/apps` — forget one app, so the
/// next step into it asks again.
pub(super) async fn revoke_app_handler(
    State(state): State<Arc<WebState>>,
    Json(body): Json<RevokeAppBody>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = state.data_dir.as_deref() else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut policy = super::computer_use_policy::AppPolicy::load(dir);
    let removed = policy.revoke(body.app_id.trim());
    state.app_gate.forget(body.app_id.trim());
    policy
        .save(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    Ok(Json(serde_json::json!({
        "ok": true, "removed": removed, "apps": policy.ids(),
    })))
}

/// `POST /api/settings/skydive/reset-memory` — forget what the live
/// call remembered between calls.
pub(super) async fn reset_skydive_memory_handler(
    State(state): State<Arc<WebState>>,
) -> std::result::Result<Json<serde_json::Value>, (StatusCode, Json<serde_json::Value>)> {
    let Some(dir) = state.data_dir.as_deref() else {
        return Err(err_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "data_dir not attached",
        ));
    };
    let mut s = AppSettings::load(dir);
    s.skydive_memory = String::new();
    s.save(dir)
        .map_err(|e| err_json(StatusCode::INTERNAL_SERVER_ERROR, &e))?;
    Ok(Json(serde_json::json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_settings_roundtrip_and_media_sync() {
        let tmp = std::env::temp_dir().join(format!("pc-app-settings-{}", uuid::Uuid::new_v4()));
        let s = AppSettings {
            theme: "light".into(),
            theme_mode: "light".into(),
            theme_preset: "paper-light".into(),
            accent_color: "emerald".into(),
            live_one_click_start: true,
            live_voice: "Aoede".into(),
            live_vad_profile: "calm".into(),
            video_model: "omni-next".into(),
            system_prompt_append: "Immer kurz auf Deutsch.".into(),
            ..AppSettings::default()
        };
        s.save(&tmp).expect("save");
        let loaded = AppSettings::load(&tmp);
        assert_eq!(loaded, s);
        let mc = loaded.to_media_config();
        assert_eq!(mc.video_model.as_deref(), Some("omni-next"));
        assert!(mc.image_model.is_none());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn legacy_theme_fields_migrate_on_load() {
        // Pre-unification file: mode under `theme`, no preset field,
        // and the old single-valued "amber" accent (= no override).
        let tmp =
            std::env::temp_dir().join(format!("pc-app-settings-legacy-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).expect("mkdir");
        std::fs::write(
            tmp.join(APP_SETTINGS_FILE),
            r#"{"theme":"light","accent_color":"amber"}"#,
        )
        .expect("write legacy");
        let loaded = AppSettings::load(&tmp);
        assert_eq!(loaded.theme, "light");
        assert_eq!(loaded.theme_mode, "light");
        assert_eq!(loaded.theme_preset, "paper-light");
        assert_eq!(loaded.accent_color, "");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn normalize_theme_fields_preset_pulls_mode() {
        let mut s = AppSettings {
            theme: "dark".into(),
            theme_mode: "dark".into(),
            theme_preset: "paper-light".into(),
            accent_color: "cobalt".into(),
            ..AppSettings::default()
        };
        normalize_theme_fields(&mut s);
        assert_eq!(s.theme_mode, "light");
        assert_eq!(s.theme_preset, "paper-light");
        assert_eq!(s.accent_color, "cobalt");
        // Invalid values fall back to the mode default + no override.
        let mut bad = AppSettings {
            theme: "sepia".into(),
            theme_mode: String::new(),
            theme_preset: "nope".into(),
            accent_color: "amber".into(),
            theme_background: "#12ab9F".into(),
            theme_foreground: "red;}".into(),
            ..AppSettings::default()
        };
        normalize_theme_fields(&mut bad);
        assert_eq!(bad.theme_background, "#12ab9F");
        assert_eq!(bad.theme_foreground, "");
        assert_eq!(bad.theme_mode, "dark");
        assert_eq!(bad.theme_preset, "copper-graphite");
        assert_eq!(bad.accent_color, "");
    }
}
