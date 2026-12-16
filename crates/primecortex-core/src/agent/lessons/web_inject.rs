//! Observation-time web lesson injection (T32 review item 3):
//! after the first successful browser.open/browser.run result
//! of a turn, lessons scoped to exactly that page structure
//! (path pattern and title tokens) append to the tool result.

use super::super::*;

/// First http(s) URL named by a browser call: explicit url-ish
/// argument keys first, then a bounded recursive scan of the
/// arguments (browser.run action lists), then the result's own
/// url fields / text. `None` when the call names no URL.
fn web_url_of(arguments: &serde_json::Value, content: &serde_json::Value) -> Option<String> {
    fn find_url(value: &serde_json::Value, depth: usize) -> Option<String> {
        if depth > 4 {
            return None;
        }
        match value {
            serde_json::Value::String(s) => {
                let lower = s.to_ascii_lowercase();
                (lower.starts_with("http://") || lower.starts_with("https://")).then(|| s.clone())
            }
            serde_json::Value::Array(items) => items.iter().find_map(|v| find_url(v, depth + 1)),
            serde_json::Value::Object(map) => map.values().find_map(|v| find_url(v, depth + 1)),
            _ => None,
        }
    }
    for key in ["url", "input", "href", "target"] {
        if let Some(url) = arguments
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| s.contains("://"))
        {
            return Some(url.to_owned());
        }
    }
    if let Some(url) = find_url(arguments, 0) {
        return Some(url);
    }
    for key in ["url", "final_url", "href"] {
        if let Some(url) = content
            .get(key)
            .and_then(|v| v.as_str())
            .filter(|s| s.contains("://"))
        {
            return Some(url.to_owned());
        }
    }
    find_url(content, 0)
}

impl Agent {
    /// T32 observation-time web lesson injection: after the first
    /// successful `browser.open`/`browser.run` result of a turn,
    /// the page title and path are known, so lessons scoped to
    /// exactly this page structure (path pattern **and** title
    /// tokens — never path-only) are appended to the tool result
    /// as a bounded, labelled block, once per turn per page
    /// structure. Same render caps, budget and attribution
    /// bookkeeping as turn-start lessons (`RenderedLesson` with
    /// `sent_at_call` = the call-log length at append time, so
    /// only later calls can earn followed credit). Best effort:
    /// no store / no URL / no match changes nothing.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::agent) fn inject_web_lessons_for_browser_result(
        &self,
        call_name: &str,
        arguments: &serde_json::Value,
        content: &mut serde_json::Value,
        state: &mut LessonTurnState,
        injection_plan: &mut Vec<InjectionPlanRow>,
        call_log_len: usize,
    ) {
        if call_name != "browser.open" && call_name != "browser.run" {
            return;
        }
        if !self.cfg.lesson_store_mode.allows_injection() {
            return;
        }
        let Some(store) = &self.cfg.profile_store else {
            return;
        };
        let Some(url) = web_url_of(arguments, content) else {
            return;
        };
        let title = super::discovered_shape::title_from_text(
            &super::discovered_detect::content_text(content),
        );
        let scope = primecortex_memory::web_scope(&url, &title);
        if !state.served_scope_globs.insert(scope.clone()) {
            return;
        }
        let Ok(guard) = store.lock() else {
            return;
        };
        let Ok(ranked) = guard.lessons_for_fingerprint(&scope) else {
            return;
        };
        // T35 read-time filter: pre-gate junk never renders at
        // observation time either; skips are counted once.
        let mut picked = None;
        for lesson in ranked {
            if !matches!(
                lesson.trigger,
                primecortex_memory::LessonTrigger::TaskStart
                    | primecortex_memory::LessonTrigger::FirstTouch
            ) {
                continue;
            }
            if !primecortex_memory::lessons_quality::validate_lesson_text(&lesson.text).passed {
                injection_plan.push((
                    "lesson".to_owned(),
                    lesson.id.clone(),
                    i64::try_from(lesson.text.chars().count() + 3).unwrap_or(i64::MAX),
                    "store:invalid_skipped".to_owned(),
                    false,
                ));
                continue;
            }
            picked = Some(lesson);
            break;
        }
        let Some(lesson) = picked else {
            return;
        };
        if state.rendered.len() >= LESSON_INJECTION_TOP_K {
            return;
        }
        let header = "\n\n## Lessons for this page (from prior sessions)\n";
        let room = LESSON_INJECTION_MAX_CHARS.saturating_sub(header.chars().count());
        let mut line = format!("- {}\n", lesson.text);
        if line.chars().count() > room {
            line = line.chars().take(room).collect();
        }
        let block_chars = header.chars().count() + line.chars().count();
        let shown_chars = i64::try_from(line.chars().count()).unwrap_or(i64::MAX);
        if self.cfg.lesson_store_mode.is_holdout() {
            injection_plan.push((
                "lesson".to_owned(),
                lesson.id.clone(),
                shown_chars,
                crate::session_store::INJECTION_PROVENANCE_STORE_SHADOW.to_owned(),
                false,
            ));
            return;
        }
        if state.rendered_chars + block_chars > LESSON_INJECTION_TURN_BUDGET_CHARS {
            injection_plan.push((
                "lesson".to_owned(),
                lesson.id.clone(),
                shown_chars,
                "store:budget".to_owned(),
                false,
            ));
            return;
        }
        match content {
            serde_json::Value::String(s) => {
                s.push_str(header);
                s.push_str(&line);
            }
            serde_json::Value::Object(map) => {
                map.insert(
                    "lessons_for_this_page".to_owned(),
                    serde_json::Value::String(format!("{}{line}", header.trim_start())),
                );
            }
            other => {
                *other = serde_json::Value::String(format!("{other}{header}{line}"));
            }
        }
        let mut exclude: Vec<String> = primecortex_memory::title_tokens(&title);
        for seg in primecortex_memory::url_path_pattern(&url).split('/') {
            if !seg.is_empty() && !exclude.contains(&seg.to_owned()) {
                exclude.push(seg.to_owned());
            }
        }
        state.rendered.push(RenderedLesson {
            id: lesson.id.clone(),
            text: lesson.text.clone(),
            action: lesson.structure.action.clone(),
            exclude,
            sent_at_call: Some(call_log_len),
        });
        state.rendered_chars += block_chars;
        injection_plan.push((
            "lesson".to_owned(),
            lesson.id,
            shown_chars,
            crate::session_store::INJECTION_PROVENANCE_STORE.to_owned(),
            true,
        ));
    }
}
