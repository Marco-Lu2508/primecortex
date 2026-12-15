//! Outbound gateway delivery for proactive cards.

use super::state::{ActionCard, ProactiveGatewayTarget, ProactivePriority};

/// Optional outbound delivery of an `Urgent` / `Action` card to configured gateways
/// (Nextcloud Talk, Slack, Discord, generic webhook). Expands `${ENV_VAR}` at send time.
pub async fn deliver_card_to_gateways(
    targets: &[ProactiveGatewayTarget],
    card: &ActionCard,
) -> Vec<(String, std::result::Result<(), String>)> {
    let mut results = Vec::new();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    for tgt in targets {
        let min_p = ProactivePriority::from_str_lossy(&tgt.min_priority);
        let should_send = matches!(
            (min_p, card.priority),
            (ProactivePriority::Urgent, ProactivePriority::Urgent)
                | (
                    ProactivePriority::Action,
                    ProactivePriority::Urgent | ProactivePriority::Action
                )
                | (ProactivePriority::Digest, _)
        );
        if !should_send {
            continue;
        }
        let url = primecortex_provider::expand_env_templates_lossy(&tgt.url);
        let text = format!(
            "[{}] {}\n{}\nEntwurf: {}",
            card.priority.as_str().to_uppercase(),
            card.title,
            card.summary,
            card.draft_action
        );
        let payload = match tgt.kind.to_ascii_lowercase().as_str() {
            "discord" => serde_json::json!({ "content": text }),
            "slack" => serde_json::json!({ "text": text }),
            "nextcloud_talk" => serde_json::json!({ "message": text }),
            _ => serde_json::json!({
                "id": card.id,
                "priority": card.priority.as_str(),
                "title": card.title,
                "summary": card.summary,
                "draft_action": card.draft_action,
            }),
        };
        let mut req = client.post(url.trim()).json(&payload);
        if let Some(ref auth) = tgt.auth_header {
            let expanded = primecortex_provider::expand_env_templates_lossy(auth);
            if !expanded.trim().is_empty() {
                req = req.header("Authorization", expanded.trim());
            }
        }
        let res = match req.send().await {
            Ok(r) if r.status().is_success() => Ok(()),
            Ok(r) => Err(format!("HTTP {}", r.status().as_u16())),
            Err(e) => Err(e.to_string()),
        };
        results.push((tgt.name.clone(), res));
    }
    results
}
