//! Tool names on the wire.
//!
//! PrimeCortex names tools `fs.read`, but OpenAI, Anthropic, Azure and
//! Bedrock only accept `[a-zA-Z0-9_-]{1,64}` and refuse the whole
//! request otherwise. Requests are rewritten before they are sent and
//! tool calls are mapped back, so nothing else sees the wire names.

use crate::{CompletionRequest, ProviderEvent};
use futures::StreamExt as _;
use futures::stream::Stream;
use primecortex_types::{ContentPart, Result};
use std::collections::HashMap;
use std::pin::Pin;

const MAX_LEN: usize = 64;

/// Valid form of `name`; two different names may share one.
pub(crate) fn wire_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '_' | '-' => out.push(c),
            '.' => out.push_str("__"),
            _ => out.push('_'),
        }
    }
    if out.len() > MAX_LEN {
        // Only ASCII is left, so cutting at any byte is fine.
        out.truncate(MAX_LEN - 9);
        out.push_str(&format!("_{:08x}", fnv1a(name)));
    }
    out
}

fn fnv1a(s: &str) -> u32 {
    s.bytes().fold(0x811c_9dc5, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// Wire name to original name, for the tools of one request.
pub(crate) struct WireNames(HashMap<String, String>);

impl WireNames {
    pub(crate) fn new<'a>(names: impl Iterator<Item = &'a str>) -> Self {
        let mut map: HashMap<String, String> = HashMap::new();
        for name in names {
            let mut wire = wire_name(name);
            if map.get(&wire).is_some_and(|other| other != name) {
                wire.truncate(MAX_LEN - 9);
                wire.push_str(&format!("_{:08x}", fnv1a(name)));
            }
            map.insert(wire, name.to_owned());
        }
        Self(map)
    }

    /// Rewrite the tools and the calls in the history.
    pub(crate) fn apply(req: &mut CompletionRequest) -> Self {
        let names = Self::new(req.tools.iter().map(|t| t.name.as_str()));
        let wire: HashMap<&str, &str> = names
            .0
            .iter()
            .map(|(w, n)| (n.as_str(), w.as_str()))
            .collect();
        let encode = |name: &mut String| {
            *name = wire
                .get(name.as_str())
                .map_or_else(|| wire_name(name), |w| (*w).to_owned());
        };
        for tool in &mut req.tools {
            encode(&mut tool.name);
        }
        for part in req.messages.iter_mut().flat_map(|m| &mut m.content) {
            if let ContentPart::ToolCall { name, .. } | ContentPart::ToolResult { name, .. } = part
            {
                encode(name);
            }
        }
        names
    }

    pub(crate) fn original(&self, wire: &str) -> String {
        self.0.get(wire).cloned().unwrap_or_else(|| wire.to_owned())
    }

    /// Map the tool calls of a response back.
    pub(crate) fn decode(
        self,
        stream: Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>>,
    ) -> Pin<Box<dyn Stream<Item = Result<ProviderEvent>> + Send>> {
        Box::pin(stream.map(move |event| {
            event.map(|event| match event {
                ProviderEvent::ToolCall(mut call) => {
                    call.name = self.original(&call.name);
                    ProviderEvent::ToolCall(call)
                }
                other => other,
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolCallRequest;
    use primecortex_types::{Message, Role, ToolDefinition};

    fn valid(name: &str) -> bool {
        (1..=MAX_LEN).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[tokio::test]
    async fn requests_get_valid_names_and_calls_come_back_unchanged() {
        let long = format!("mcp.server.{}", "x".repeat(90));
        // `a.b` and `a__b` would collide.
        let names = ["fs.read", "a.b", "a__b", "mcp:größe", long.as_str()];
        let mut req = CompletionRequest {
            system: String::new(),
            messages: vec![Message {
                role: Role::Assistant,
                content: vec![ContentPart::ToolCall {
                    id: "1".into(),
                    name: "a__b".into(),
                    arguments: serde_json::json!({}),
                }],
            }],
            tools: names
                .iter()
                .map(|n| ToolDefinition {
                    name: (*n).to_owned(),
                    description: String::new(),
                    parameters: serde_json::json!({}),
                    requires_approval: false,
                    mutates: false,
                })
                .collect(),
            reasoning_effort: String::new(),
            max_tokens: None,
            response_format: None,
        };
        let map = WireNames::apply(&mut req);
        let wire: Vec<String> = req.tools.iter().map(|t| t.name.clone()).collect();
        assert!(wire.iter().all(|n| valid(n)), "{wire:?}");
        assert_eq!(wire[0], "fs__read");
        let ContentPart::ToolCall { name, .. } = &req.messages[0].content[0] else {
            panic!("tool call expected");
        };
        assert_eq!(*name, wire[2], "history uses the name of its tool");
        let events: Vec<Result<ProviderEvent>> = wire
            .iter()
            .map(|n| {
                Ok(ProviderEvent::ToolCall(ToolCallRequest {
                    id: "1".into(),
                    name: n.clone(),
                    arguments: serde_json::json!({}),
                }))
            })
            .collect();
        let back: Vec<String> = map
            .decode(Box::pin(futures::stream::iter(events)))
            .map(|e| match e {
                Ok(ProviderEvent::ToolCall(c)) => c.name,
                other => panic!("{other:?}"),
            })
            .collect()
            .await;
        assert_eq!(back, names);
    }
}
