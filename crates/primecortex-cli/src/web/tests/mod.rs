use super::*;

pub mod audit;
pub mod auth_providers;
pub mod memory;
pub mod ui_assets;

#[tokio::test]
async fn fake_provider_collects_text() {
    let p = primecortex_provider::fake::FakeProvider::text_only("ready");
    assert_eq!(collect_text(&p).await, "ready");
}
