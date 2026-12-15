//! Action-audit query and OpenTelemetry export over the session db.

use primecortex_types::{ContentPart, Result, Role, SessionId};

use super::api::{SessionStore, T_LEDGER, T_META, db_err};
use super::state::{ActionAuditRow, LedgerEntry};

impl SessionStore {
    pub fn query_action_audit(&self, since_unix: i64, limit: usize) -> Result<Vec<ActionAuditRow>> {
        let mut out: Vec<ActionAuditRow> = Vec::new();
        let cap = limit.clamp(1, 500);

        let ledger_rows = self.db.scan_prefix(T_LEDGER, b"").map_err(db_err)?;
        let all_entries: Vec<LedgerEntry> = ledger_rows
            .iter()
            .filter_map(|(_, b)| serde_json::from_slice(b).ok())
            .collect();
        let mut effects: Vec<&LedgerEntry> = all_entries
            .iter()
            .filter(|e| e.created_at >= since_unix)
            .collect();
        effects.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.seq.cmp(&a.seq))
        });
        for e in effects.into_iter().take(cap) {
            out.push(ActionAuditRow {
                kind: "tool_effect".to_owned(),
                session_id: e.session_id.clone(),
                tool: e.tool.clone(),
                status: e.status.clone(),
                detail: e.effect_key.clone(),
                created_at: e.created_at,
            });
        }

        if out.len() < cap {
            let remaining = cap - out.len();
            // Sessions newest-activity first, messages newest first —
            // same order as the old `ORDER BY s.updated_at DESC,
            // m.seq DESC` query. The old code scanned at most
            // `remaining * 4` message rows; this scans the same
            // session-ordered prefix and stops at the cap.
            let mut sessions: Vec<super::state::StoredSessionMeta> = self
                .db
                .scan_prefix(T_META, b"")
                .map_err(db_err)?
                .iter()
                .filter_map(|(_, b)| serde_json::from_slice(b).ok())
                .filter(|m: &super::state::StoredSessionMeta| m.session.updated_at >= since_unix)
                .collect();
            sessions.sort_by_key(|a| std::cmp::Reverse(a.session.updated_at));
            let scan_budget = remaining.saturating_mul(4);
            let mut scanned = 0usize;
            'outer: for stored in &sessions {
                let messages = super::api::read_messages(&self.db, &stored.session.id.to_string())
                    .unwrap_or_default();
                for (seq, msg) in messages.iter().enumerate().rev() {
                    let _ = seq;
                    if scanned >= scan_budget {
                        break 'outer;
                    }
                    scanned += 1;
                    for part in &msg.content {
                        if let ContentPart::ToolCall {
                            name, arguments, ..
                        } = part
                        {
                            out.push(ActionAuditRow {
                                kind: "tool_call".to_owned(),
                                session_id: stored.session.id.to_string(),
                                tool: name.clone(),
                                status: "recorded".to_owned(),
                                detail: arguments.to_string().chars().take(160).collect(),
                                created_at: stored.session.updated_at,
                            });
                            if out.len() >= cap {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        Ok(out)
    }

    /// Export one session's transcript, ledger effects, and injection events
    /// as an OpenTelemetry-compatible OTLP JSON `resourceSpans` document
    /// (Grok Bot OpenTelemetry export parity).

    pub fn export_otel_json(&self, id: SessionId) -> Result<serde_json::Value> {
        let (session, messages) = self.load(id)?;
        let ledger = self.ledger_entries(id, 500).unwrap_or_default();
        let injections = self.turn_injections(&id.to_string()).unwrap_or_default();
        let trace_id = format!("{:032x}", id.as_u128());
        let mut spans: Vec<serde_json::Value> = Vec::new();
        let base_ns = u64::try_from(session.created_at.max(0)).unwrap_or(0) * 1_000_000_000;

        for (idx, msg) in messages.iter().enumerate() {
            let span_id = format!("{:016x}", (idx as u64) + 1);
            let role = match msg.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::Tool => "tool",
            };
            let tool_names: Vec<String> =
                msg.content
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::ToolCall { name, .. }
                        | ContentPart::ToolResult { name, .. } => Some(name.clone()),
                        _ => None,
                    })
                    .collect();
            spans.push(serde_json::json!({
                "traceId": trace_id,
                "spanId": span_id,
                "name": format!("primecortex.message.{role}"),
                "kind": 1,
                "startTimeUnixNano": (base_ns + (idx as u64) * 1_000_000).to_string(),
                "endTimeUnixNano": (base_ns + ((idx as u64) + 1) * 1_000_000).to_string(),
                "attributes": [
                    {"key": "gen_ai.system", "value": {"stringValue": session.provider}},
                    {"key": "gen_ai.request.model", "value": {"stringValue": session.model}},
                    {"key": "primecortex.role", "value": {"stringValue": role}},
                    {"key": "primecortex.seq", "value": {"intValue": idx as i64}},
                    {"key": "primecortex.tools", "value": {"stringValue": tool_names.join(",")}},
                ],
            }));
        }
        for (idx, eff) in ledger.iter().enumerate() {
            let span_id = format!("{:016x}", 0x10_000 + (idx as u64));
            let eff_ns = u64::try_from(eff.created_at.max(0)).unwrap_or(0) * 1_000_000_000;
            spans.push(serde_json::json!({
                "traceId": trace_id,
                "spanId": span_id,
                "name": format!("primecortex.tool_effect.{}", eff.tool),
                "kind": 1,
                "startTimeUnixNano": eff_ns.to_string(),
                "endTimeUnixNano": (eff_ns + 1_000_000).to_string(),
                "attributes": [
                    {"key": "tool.name", "value": {"stringValue": eff.tool}},
                    {"key": "tool.status", "value": {"stringValue": eff.status}},
                    {"key": "tool.effect_key", "value": {"stringValue": eff.effect_key}},
                ],
            }));
        }
        Ok(serde_json::json!({
            "resourceSpans": [{
                "resource": {
                    "attributes": [
                        {"key": "service.name", "value": {"stringValue": "primecortex"}},
                        {"key": "session.id", "value": {"stringValue": id.to_string()}},
                        {"key": "session.cwd", "value": {"stringValue": session.cwd}},
                        {"key": "primecortex.injections_count", "value": {"intValue": injections.len() as i64}},
                    ]
                },
                "scopeSpans": [{
                    "scope": {"name": "primecortex-core", "version": env!("CARGO_PKG_VERSION")},
                    "spans": spans
                }]
            }]
        }))
    }
}
