//! Discovered-procedure lesson writing (T32): template/reflector
//! distillation behind the guard, structure/subject scoping, and
//! the store write. Detection lives in `discovered_detect`;
//! shapes in `discovered_shape`; guards in `discovered_guard`.

use std::sync::Arc;

use primecortex_provider::Provider;
use primecortex_types::Message;

use super::super::*;
use super::discovered::{DiscoveredFacts, DiscoveredKind, TurnStructure};
use super::discovered_detect::content_text;
use super::discovered_shape::title_from_text;

/// Deterministic "When <trigger>, <action>" template for one
/// fact (fake/offline path; also the live path's fallback when a
/// reflector draft fails a gate). Built only from sanitized
/// shapes — the final answer never enters.
#[must_use]
pub(crate) fn template_lesson(facts: &DiscoveredFacts) -> String {
    match facts.kind {
        DiscoveredKind::FailedRetry => {
            if facts.shape.is_empty() || facts.shape == facts.program {
                format!(
                    "When `{target}` fails ({cls}), retry it with changed arguments \
                     instead of repeating the failing form.",
                    target = if facts.program.is_empty() {
                        facts.tool.as_str()
                    } else {
                        facts.program.as_str()
                    },
                    cls = facts.fail_class,
                )
            } else if facts.program.is_empty() {
                format!(
                    "When `{tool}` fails ({cls}), retry it with changed arguments \
                     (keys: {shape}) instead of repeating the failing form.",
                    tool = facts.tool,
                    cls = facts.fail_class,
                    shape = facts.shape,
                )
            } else {
                format!(
                    "When `{prog}` fails ({cls}), retry it with the changed arguments \
                     `{shape}` instead of repeating the failing form.",
                    prog = facts.program,
                    cls = facts.fail_class,
                    shape = facts.shape,
                )
            }
        }
        DiscoveredKind::VerifyRetry => format!(
            "When the verification `{prog}` fails, fix the cause first and \
             re-run `{prog}` until it passes instead of repeating the same run.",
            prog = if facts.shape.is_empty() {
                facts.program.as_str()
            } else {
                facts.shape.as_str()
            },
        ),
        DiscoveredKind::Exploration => {
            // T35 shapes (see `discovered_path`); anything else
            // renders legacy text (never stores).
            if let Some((chain, pattern)) = facts.shape.split_once(" @ ") {
                format!(
                    "When exploring this site takes many steps, follow {chain} \
                     (path `{pattern}`) directly instead of browsing broadly first."
                )
            } else if facts.shape.contains('|') || facts.shape.starts_with("cmd:") {
                // T37: drop garbled items; none left = empty.
                let items: Vec<String> = facts
                    .shape
                    .split('|')
                    .filter(|s| !s.is_empty())
                    .filter_map(|s| {
                        let item = s.trim_start_matches("cmd:");
                        (!primecortex_memory::lesson_hygiene::path_item_is_garbled(item))
                            .then(|| format!("`{}`", item))
                    })
                    .collect();
                let joined = items.join(", ");
                if joined.is_empty() {
                    String::new()
                } else {
                    format!(
                        "When exploring this workspace takes many steps, go directly to {joined} \
                         instead of browsing broadly first."
                    )
                }
            } else {
                format!(
                    "When exploring this workspace takes many steps, follow the short \
                     path `{shape}` directly instead of browsing broadly first.",
                    shape = facts.shape,
                )
            }
        }
    }
}

/// Page title of a web turn, extracted mechanically from tool
/// results in the slice (`<title>…</title>` or a `"title": "…"`
/// JSON field); empty when no result carries one.
fn title_from_history(history: &[Message]) -> String {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    for message in &history[start..] {
        for part in &message.content {
            if let ContentPart::ToolResult { content, .. } = part {
                let title = title_from_text(&content_text(content));
                if !title.is_empty() {
                    return title;
                }
            }
        }
    }
    String::new()
}

/// Scope for one fact: a workspace subject (relative program/
/// script path from the triggering calls) scopes by subject —
/// served wherever that subject exists, precision-tagged with
/// the turn-start workspace fingerprint; a web turn (path probe
/// present and a browser tool ran) scopes by the full web
/// fingerprint (path + title from the turn's own results);
/// anything else scopes by the turn-start workspace fingerprint
/// (possibly empty = global).
pub(super) fn scope_for(
    structure: &TurnStructure,
    facts: &DiscoveredFacts,
    history: &[Message],
) -> String {
    if !facts.subject.is_empty() {
        let fp =
            (!structure.workspace_scope.is_empty()).then_some(structure.workspace_scope.as_str());
        return primecortex_memory::subject_scope(&facts.subject, fp);
    }
    if !structure.web_path_probe.is_empty() && facts.tool.starts_with("browser.") {
        let path_hash = structure
            .web_path_probe
            .strip_prefix("fpweb:")
            .unwrap_or_default();
        let title_hash = primecortex_memory::web_title_hash(&title_from_history(history));
        return format!("fpweb:{path_hash}:{title_hash}");
    }
    structure.workspace_scope.clone()
}

/// Live distillation: ONE provider call (≤400 tokens, the
/// reflector discipline) asking for a guarded "When …" lesson.
/// A `fake`-slug provider never gets called (template instead,
/// mirroring the Reflector's fake guard); any provider/parse/
/// guard failure falls back to the deterministic template.
pub(super) async fn distill_live(
    facts: &DiscoveredFacts,
    provider: Option<&Arc<dyn Provider>>,
    history: &[Message],
) -> String {
    let template = template_lesson(facts);
    let Some(provider) = provider else {
        return template;
    };
    if provider.slug() == "fake" {
        return template;
    }
    let digest = crate::reflect::render_episode_digest(history);
    let req = primecortex_provider::CompletionRequest {
        system: "You write ONE reusable procedure lesson from a discovered path. \
                 Form: \"When <trigger condition>, <action>\". At most 400 characters. \
                 Never include task answer values (numbers, names, prices, codes), \
                 secrets, absolute paths, host names or ports. Quote only navigation \
                 link texts, path patterns, file names, flag names and command \
                 shapes from the episode — never a chain of tool names."
            .to_owned(),
        messages: vec![Message::user(format!(
            "Discovered pattern: kind={kind:?} tool={tool} program={program} \
             working shape={shape} failure was: {cls}. Episode digest:\n{digest}",
            kind = facts.kind,
            tool = facts.tool,
            program = facts.program,
            shape = facts.shape,
            cls = facts.fail_class,
        ))],
        tools: Vec::new(),
        reasoning_effort: String::new(),
        max_tokens: Some(400),
        response_format: None,
    };
    let mut raw = String::new();
    let Ok(mut stream) = provider.stream(req).await else {
        return template;
    };
    use futures::StreamExt as _;
    while let Some(event) = stream.next().await {
        match event {
            Ok(primecortex_provider::ProviderEvent::TextDelta(t)) => raw.push_str(&t),
            Ok(_) => {}
            Err(_) => return template,
        }
    }
    let draft = raw.trim().trim_matches('"');
    draft.chars().take(600).collect()
}

/// Final answer text of the turn slice (the guard's value source).
pub(super) fn final_answer_of(history: &[Message]) -> String {
    let start = history
        .iter()
        .rposition(|m| m.role == Role::User)
        .unwrap_or(0);
    history[start..]
        .iter()
        .rev()
        .find(|m| m.role == Role::Assistant)
        .map(Message::plain_text)
        .unwrap_or_default()
}

pub(crate) use super::discovered_persist::write_discovered_lessons;
