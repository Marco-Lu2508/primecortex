//! Persistent, ultra-fast pure-Rust CDP browser sessions: model-facing
//! `browser.open` (ephemeral), `browser.open_profile` (persistent named
//! profile), `browser.snapshot`, `browser.eval`, `browser.screenshot`,
//! `browser.close` here (interaction goes through `browser.cua`); the internal
//! `web_browser_*` functions serve the web UI route unchanged.
//!
//! Zero Playwright, zero Node.js: speaks Chrome DevTools Protocol directly over
//! `tokio-tungstenite` WebSockets to a locally configured Chromium binary
//! (`PRIMECORTEX_CHROMIUM`, or auto-detected `chromium`/`google-chrome`).
//!
//! Key upgrades over stateless `browser.fetch`/`click`:
//! - **Stateful sessions** keyed by agent `session_id`: cookies, logins, tabs,
//!   and optional persistent `profile_dir` survive across turns.
//! - **Stealth CDP init script** (`Page.addScriptToEvaluateOnNewDocument`):
//!   masks `navigator.webdriver`, sets realistic `navigator.languages`/`plugins`,
//!   and normalizes headless automation fingerprints.
//! - **Compact Accessibility-Tree snapshot with `@e1`, `@e2` refs**:
//!   `browser.snapshot` returns interactive elements with refs and CSS-pixel
//!   boxes (the `@eN` scheme of the session snapshot).
//!
//! Layout: `types` (wire types + stealth script), `conn`/`conn_api` (CDP
//! actor), `session` (session state + registry), `launch`/`profile`
//! (Chromium launch, Xvfb, profile dirs), `web_api`/`render`/`input`/
//! `view`/`tabs` (`web_browser_*` surface), `tools`/`tools_extra` (Tool
//! impls), `human` (paced input), `frames`/`banner` (OOPIF, consent, AX
//! refs). Every name previously at `browser_session::*` is re-exported
//! here unchanged.

pub(crate) use futures::{SinkExt, StreamExt};
pub(crate) use primecortex_types::{PrimeCortexError, Result, ToolDefinition, ToolOutput};
pub(crate) use std::collections::HashMap;
pub(crate) use std::net::SocketAddr;
pub(crate) use std::path::PathBuf;
pub(crate) use std::process::{Child, Command, Stdio};
pub(crate) use std::sync::atomic::{AtomicU64, Ordering};
pub(crate) use std::sync::{Arc, Mutex, OnceLock};
pub(crate) use std::time::Duration;
pub(crate) use tokio::net::TcpStream;
pub(crate) use tokio::sync::{mpsc, oneshot, watch};
pub(crate) use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite::Message};

pub(crate) use super::browser_allowlist::{
    AllowPrivateFetch, PrivateOriginAllowlist, allow_private_fetch_flag, resolve_browser_allowlist,
};
pub(crate) use super::browser_cdp::{
    chromium_argv, chromium_argv_pipe, chromium_env, ephemeral_profile_dir, extract_rendered_text,
    free_port,
};
pub(crate) use super::browser_diag::{StderrCapture, discover_page_diag};
pub(crate) use super::browser_guard::{
    ActionGate, box_from_content_quad, gate_click, not_executed_entries, strip_control_chars,
};
pub(crate) use super::browser_lang::browser_language;
pub(crate) use super::browser_proxy::BrowserProxy;
pub(crate) use super::path::{
    optional_bool, optional_string, optional_usize, required_string, resolve_confined_no_git,
};
pub(crate) use super::proc::{configure_process_group_std as configure_process_group, kill_tree};
pub(crate) use super::web_http::{guard_url_with_allowlist, parse_http_url};
pub(crate) use crate::{Tool, ToolContext};

mod banner;
mod chat_session;
pub mod clip_encoder;
pub mod clip_tool;
mod conn;
mod conn_api;
mod conn_reader;
mod consent;
#[cfg(test)]
mod consent_fixtures;
mod consent_labels;
mod default_session;
mod digest;
mod digest_cache;
pub(crate) mod fetch_policy;
mod find;
pub(crate) mod find_util;
mod frame_parity;
mod frames;
mod guards;
mod human;
mod input;
mod launch;
mod native;
mod netidle;
mod pipe;
mod pipe_connect;
mod profile;
mod render;
mod run;
mod run_act;
mod run_act2;
mod run_action_keys;
mod run_extract;
mod run_fill;
pub mod screencast;
mod session;
pub(crate) mod shape;
mod shape_payload;
mod site_tools;
mod tabs;
mod tools;
mod tools_extra;
mod types;
mod user_browser;
mod view;
mod wait;
mod wait_change;
mod web_api;
mod web_site_tools;

pub use clip_tool::BrowserClipTool;
pub use find::BrowserFindTool;
pub use frames::extract_interactive_ax_refs;
pub use input::{
    web_browser_action, web_browser_frame, web_browser_key, web_browser_key_fast,
    web_browser_mouse, web_browser_mouse_fast, web_browser_navigate,
};
pub use launch::web_browser_available;
pub use run::BrowserRunTool;
pub use site_tools::{BrowserHistorySearchTool, BrowserSiteToolsTool};
pub use tabs::{
    web_browser_close, web_browser_close_tab, web_browser_new_tab, web_browser_switch_tab,
    web_browser_tabs,
};
pub use tools::{BrowserOpenProfileTool, BrowserOpenTool, BrowserSnapshotTool};
pub use tools_extra::{BrowserCloseTool, BrowserEvalTool, BrowserScreenshotTool};
pub use types::{
    AxRef, BrowserCursorEvent, BrowserFrame, BrowserPageMeta, BrowserScreencastPacket,
    BrowserSessionInfo, BrowserTabInfo, STEALTH_INIT_SCRIPT,
};
pub use view::{
    web_browser_cursor_at, web_browser_resize, web_browser_resize_dpr,
    web_browser_subscribe_cursor, web_browser_subscribe_stream,
};
pub use wait::BrowserWaitTool;
pub use web_api::{web_browser_list, web_browser_open};
pub(crate) use web_api::{web_browser_open_as, web_browser_open_with};
pub use web_site_tools::{
    ANNOTATE_IN_PAGE_JS, web_browser_annotate_result, web_browser_annotate_toggle,
    web_browser_site_tool_call, web_browser_site_tools,
};

pub(crate) use banner::handle_consent_banner;
#[cfg(test)]
pub(crate) use banner::handle_consent_banner_with_policy;
pub(crate) use chat_session::{
    claim_shared, new_session_key, open_own_tab, release_shared, shared_is_free,
};
pub(crate) use conn::{CdpConn, CdpWs};
pub(crate) use conn_api::{decode_base64_std, decode_base64_std_pub};
pub(crate) use consent::{
    ConsentButtonKind, ConsentCandidate, ConsentPolicy, ConsentReport, attach_refs_by_name,
    classify_consent_label, report_from_candidates, select_reject_index,
};
pub use default_session::current_browser_session;
pub(crate) use default_session::{
    SHARED_BROWSER_SESSION, browser_unknown_key_warning, clear_last_browser_sessions,
    forget_last_browser_session, last_browser_session, normalize_browser_args,
    normalize_browser_args_lenient, normalize_object_keys, reject_unknown_browser_keys,
    remember_last_browser_session, resolve_browser_session, resolve_browser_session_or_shared,
};
pub(crate) use digest::{
    STRUCTURED_TEXT_FN_JS, build_page_digest, cap_digest, structured_text_eval,
};
pub(crate) use digest_cache::{CachedDigest, DIGEST_CACHE_NOTE};
pub(crate) use frame_parity::append_frame_blocks;
pub(crate) use frames::{collect_child_frames, eval_oopif_target_for, find_iframe_viewport_offset};
pub(crate) use guards::{
    guard_browse, guard_cdp, guard_page, guard_sign_in, record_user_visit, refresh_policy,
};
pub(crate) use human::{
    human_click, human_click_opts, human_drag, human_move_mouse, human_scroll_at, human_type,
};
pub(crate) use launch::{
    absolute_profile_path, ensure_x11_display, find_chromium_binary, launch_isolated_session,
    reap_launched_child, reclaim_stale_profile_locks,
};
pub(crate) use native::{
    AGENT_PROFILE, NativeBrowser, NativeTab, cursor_script, enable_native_target, isolated_profile,
    launch_native_session, native_browser, sync_native_viewport,
};
pub use native::{desktop_app_available, desktop_app_request, desktop_app_request_within};
pub(crate) use pipe::{
    CdpTransport, PipeParent, chromium_argv_for_transport, preferred_cdp_transport,
    prepare_pipe_launch_std,
};
pub(crate) use pipe_connect::{
    connect_launched_cdp, list_oopif_targets, list_page_targets_for, pipe_attach_to_target,
};
pub(crate) use profile::{
    browser_profile_data_dir, resolve_browser_data_dir, resolve_profile_dir, validate_profile_name,
};
pub(crate) use render::fetch_rendered_via_session;
pub(crate) use session::{
    BROWSER_SESSION_IDLE_TTL_MS, BrowserSession, apply_authentic_browser_identity,
    get_owned_session, insert_browser_session, lookup_web_browser, now_ms, session_key,
    sessions_table, stop_session_sync, stream_views,
};
pub use session::{
    close_all_browser_sessions, close_all_browser_sessions_sync, close_browser_session,
};
pub(crate) use shape::{
    FULL_OPEN_HINT, OUTLINE_MAX_CHARS, OUTLINE_MAX_NODES, ResolvedResultShape, ResultShape,
    SHORT_EMPTY_HINT, add_shape_warning, attach_consent_refs_from_snapshot, current_result_shape,
    digest_text_is_empty, text_with_inline_frames,
};
pub(crate) use shape_payload::{
    add_safety_fields, apply_open_shape, apply_wait_shape, build_page_outline_and_digest,
    shaped_extraction,
};
pub(crate) use tools_extra::{detect_captcha_challenge, eval_string};
pub(crate) use types::{BrowserDiagnosticEntry, push_diagnostic};
pub(crate) use user_browser::{
    USER_PROFILE, chat_full_access, check_takeover, has_full_access, has_panel, is_full_access,
    is_user_browser, open_on_demand, open_user_browser, user_browser_available,
};
pub use user_browser::{
    allow_user_browser, browser_turn_begins, browser_turn_over, set_browser_panel_profile,
    set_browser_takeover,
};
pub(crate) use view::{attach_session_to_target, attach_session_to_target_pipe};

#[cfg(test)]
pub(crate) use session::{fake_shared_lock, plant_fake_session, plant_fake_shared_session};
#[cfg(feature = "test-support")]
pub use session::{fake_shared_lock_for_tests, plant_fake_browser_for_tests};

#[cfg(test)]
mod argkeys_tests;
#[cfg(test)]
mod close_tests;
#[cfg(test)]
mod conn_flag_tests;
#[cfg(test)]
mod default_session_tests;
#[cfg(test)]
mod digest_cache_tests;
#[cfg(test)]
mod efficiency38_tests;
#[cfg(test)]
mod efficiency_t59_tests;
#[cfg(test)]
mod find_tests;
#[cfg(test)]
mod permission_real_tests;
#[cfg(test)]
mod run_digest_tests;
#[cfg(test)]
mod run_fake;
#[cfg(test)]
mod run_guard_tests;
#[cfg(test)]
mod run_tests;
#[cfg(test)]
mod shape_tests;
#[cfg(test)]
mod shape_tests2;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod wait_change_tests;
