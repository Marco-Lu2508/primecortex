//! Pair-distillation grounding tests (Wave 4 items 2+3): scripted
//! reviewer replies — a rule quoting a digest token passes, a rule
//! with mechanism-shaped but absent tokens fails, provider failure
//! yields `None`. Fake/scripted providers only.

use super::*;
use primecortex_types::PrimeCortexError;

/// Scripted reviewer (pattern from `reflect.rs` tests; slug != "fake"
/// so no fake-guard interferes).
struct ScriptedReviewer {
    reply: String,
    fail: bool,
}

impl ScriptedReviewer {
    fn new(reply: &str) -> Arc<Self> {
        Arc::new(Self {
            reply: reply.to_owned(),
            fail: false,
        })
    }
    fn failing() -> Arc<Self> {
        Arc::new(Self {
            reply: String::new(),
            fail: true,
        })
    }
}

#[async_trait::async_trait]
impl Provider for ScriptedReviewer {
    fn slug(&self) -> &str {
        "scripted-reviewer"
    }
    fn default_model(&self) -> &str {
        "scripted-model"
    }
    async fn stream(
        &self,
        _req: primecortex_provider::CompletionRequest,
    ) -> primecortex_types::Result<
        std::pin::Pin<
            Box<
                dyn futures::Stream<
                        Item = primecortex_types::Result<primecortex_provider::ProviderEvent>,
                    > + Send,
            >,
        >,
    > {
        if self.fail {
            return Err(PrimeCortexError::Storage("scripted failure".into()));
        }
        let events = vec![
            Ok(primecortex_provider::ProviderEvent::TextDelta(
                self.reply.clone(),
            )),
            Ok(primecortex_provider::ProviderEvent::Done {
                finish_reason: "stop".to_owned(),
                prompt_tokens: Some(1),
                completion_tokens: Some(1),
            }),
        ];
        Ok(Box::pin(futures::stream::iter(events)))
    }
}

fn schema_reply(rule: &str) -> String {
    serde_json::json!({
        "rule": rule,
        "trigger": "first_touch",
        "scope_hint": "crates/foo/**",
        "error_hint": null,
    })
    .to_string()
}

const SUCCESS_DIGEST: &str = "[call] fs.write {\"path\": \"crates/foo/widget.rs\"}\n\
    [tool:OK] fs.write wrote crates/foo/widget.rs\n";
const FAILURE_DIGEST: &str = "[call] fs.edit {\"path\": \"crates/foo/widget.rs\", \
    \"old_string\": \"ABSENT\"}\n[tool:ERR] fs.edit old_string not found in crates/foo/widget.rs\n";

#[tokio::test]
async fn pair_rule_quoting_digest_token_passes_grounding() {
    let provider: Arc<dyn Provider> = ScriptedReviewer::new(&schema_reply(
        "When fs.edit fails in crates/foo/widget.rs, widen the unique context in crates/foo/widget.rs before retrying.",
    ));
    let got = distill_pair_lesson(SUCCESS_DIGEST, FAILURE_DIGEST, &provider).await;
    let mechanism = got.expect("digest-quoting rule passes");
    assert!(
        mechanism.rule.contains("crates/foo/widget.rs"),
        "{}",
        mechanism.rule
    );
    assert_eq!(mechanism.trigger, "first_touch");
}

#[tokio::test]
async fn pair_rule_with_absent_mechanism_tokens_fails_grounding() {
    // Mechanism-shaped (passes specificity: .toml token, [features]
    // marker) but NONE of its grounded tokens appear in either
    // digest — the episode-grounding gate must reject it.
    let provider: Arc<dyn Provider> = ScriptedReviewer::new(&schema_reply(
        "Gate tests with `#![cfg(feature = \"absent-feature\")]` under `[features]` in `Absent.toml`.",
    ));
    let got = distill_pair_lesson(SUCCESS_DIGEST, FAILURE_DIGEST, &provider).await;
    assert!(got.is_none(), "absent-token rule must fail grounding");
}

#[tokio::test]
async fn pair_distillation_provider_failure_and_empty_rule_are_none() {
    let failing: Arc<dyn Provider> = ScriptedReviewer::failing();
    assert!(
        distill_pair_lesson(SUCCESS_DIGEST, FAILURE_DIGEST, &failing)
            .await
            .is_none(),
        "provider failure -> None (silent keep of previous behaviour)"
    );
    let empty: Arc<dyn Provider> = ScriptedReviewer::new(&schema_reply(""));
    assert!(
        distill_pair_lesson(SUCCESS_DIGEST, FAILURE_DIGEST, &empty)
            .await
            .is_none(),
        "empty rule -> None"
    );
    let garbage: Arc<dyn Provider> = ScriptedReviewer::new("not json at all");
    assert!(
        distill_pair_lesson(SUCCESS_DIGEST, FAILURE_DIGEST, &garbage)
            .await
            .is_none(),
        "unparseable reply -> None"
    );
}
