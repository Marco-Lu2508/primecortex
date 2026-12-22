use super::*;

pub mod audit;
pub mod auth_providers;
pub mod host_csp;
pub mod memory;
pub mod oauth_callback;
pub mod reasoning_caps;
pub mod security_headers;
pub mod security_limits;
pub mod security_privileged;
pub mod turn_watchdog;
pub mod ui_assets;
pub mod w5_web;
pub mod w5_web_turns;
pub mod ws_tickets;

/// Serializes tests that mutate process env vars (async mutex:
/// held across awaits in the watchdog scenarios).
pub(super) static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// Test helper: hex HMAC-SHA256 for webhook signature cases.
pub(super) fn hmac_sha256(secret: &str, msg: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    use sha2::Sha256;
    type H = Hmac<Sha256>;
    let mut mac = H::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(msg);
    mac.finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Test helper: current unix time in seconds.
pub(super) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[tokio::test]
async fn fake_provider_collects_text() {
    let p = primecortex_provider::fake::FakeProvider::text_only("ready");
    assert_eq!(collect_text(&p).await, "ready");
}
