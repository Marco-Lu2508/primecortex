//! Agent methods run after the tool steps of a turn: state hints,
//! scoped-lesson injection points, reflection and injection logging.

use primecortex_tools::ToolContext;
use primecortex_types::Message;

use super::*;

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
    /// State retrieval, point (b) on-error: at the FIRST tool error
    /// of a turn, look up prior pool episodes whose normalized
    /// error class matches this error (same class, different
    /// wording still matches; different repo never matches) and
    /// append them to the dynamic suffix — clipped to the
    /// remaining [`MAX_DYNAMIC_CONTEXT_CHARS`] budget (no
    /// pc12-injectlog budget exists on this basis, so the existing
    /// total cap is the budget), capped at 1500 chars. The hit ids
    /// join `injected_ids` for the MemRL outcome pass like every
    /// other injected memory. Best effort: no store / poisoned lock
    /// / no hit changes nothing and never fails the turn. Called
    /// from the tool-error sites of the loop (malformed arguments,
    /// loop-guard nudge, dispatched/denied error output); the
    /// loop-guard *abort* ends the turn, so no next model call
    /// could consume a hint there.
    pub(super) fn state_hint_for_error(
        &self,
        raw_error: &str,
        cwd: &str,
        touched_paths: &[String],
        dynamic_context: &mut String,
        injected_ids: &mut Vec<String>,
    ) {
        let Some(store) = &self.cfg.profile_store else {
            return;
        };
        let query_signature = primecortex_memory::expel::StateSignature {
            repo_id: primecortex_memory::expel::normalize_repo_id(cwd),
            touched_paths: touched_paths.to_vec(),
            error_class: String::new(),
            normalized_errors: Vec::new(),
        };
        let hits = match store.lock() {
            Ok(guard) => {
                primecortex_memory::expel::retrieve_on_error(&guard, raw_error, &query_signature, 3)
            }
            Err(_) => Vec::new(),
        };
        if hits.is_empty() {
            return;
        }
        let remaining = MAX_DYNAMIC_CONTEXT_CHARS.saturating_sub(dynamic_context.chars().count());
        let block = render_state_hits(
            &hits,
            "Prior episodes with a similar error",
            remaining.min(1_500),
        );
        if block.is_empty() {
            return;
        }
        dynamic_context.push_str(&block);
        for hit in &hits {
            let id = hit.id.to_string();
            if !injected_ids.contains(&id) {
                injected_ids.push(id);
            }
        }
    }

    /// pc16 scoped-lesson injection for one path-touch event
    /// (turn-start prompt paths or first executed touch): collect
    /// store-ranked lessons for `paths`, keep the allowed triggers,
    /// drop already-rendered / already-served-scope lessons, split
    /// stale-scope and probation-withheld lessons into logged
    /// shadow rows, and render the admitted top-k through the shared
    /// [`append_lesson_injections`] tail (Wave 4: top-k = 1 rendered
    /// lesson per scope event, 400-char block cap, dedicated 1_200-char
    /// per-turn lesson budget outside the shared learned pool, kind
    /// `lesson` plan rows).
    /// Force semantics (pc24 + pc25 stale fix, exact): a `force`
    /// lesson bypasses the scope match (the store returns it for
    /// every path), the probation gate below AND the stale-scope
    /// check — explicitly forced placebo content renders even when
    /// its literal scope prefix does not exist (pilot2 found 0
    /// inclusions because foreign scopes were stale-blocked). The
    /// trigger filter still applies; included force lessons log
    /// provenance `store`, budget-dropped ones `store:budget`, and
    /// the 6_000-char global budget / 400-char block / top-k caps in
    /// the shared tail apply unchanged. Non-force lessons keep the
    /// stale check (`store:stale`, never renders).
    /// EVERY lesson path in the loop funnels through this collector
    /// or its on-failure twin — the probation gate
    /// ([`lesson_probation_admitted`]) therefore covers scoped,
    /// turn-start and on-failure injection alike (Opus Runde 3: a
    /// withheld (session, lesson) pair must show ZERO
    /// `included = true` rows on any path). Best effort: no store /
    /// poisoned lock / no eligible lesson changes nothing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn inject_lessons_for_scope(
        &self,
        session_id: &str,
        paths: &[String],
        allowed: &[primecortex_memory::LessonTrigger],
        cwd: &str,
        state: &mut LessonTurnState,
        dynamic_context: &mut String,
        injection_plan: &mut Vec<InjectionPlanRow>,
    ) {
        // Off arm (Opus Runde 3): no lesson injection at all — not
        // even shadow/stale/budget log rows, exactly like an empty
        // store. ReadOnly injects normally from the frozen snapshot.
        if !self.cfg.lesson_store_mode.allows_injection() {
            return;
        }
        let Some(store) = &self.cfg.profile_store else {
            return;
        };
        if paths.is_empty() {
            return;
        }
        let Ok(guard) = store.lock() else {
            return;
        };
        let mut admitted: Vec<EligibleLesson> = Vec::new();
        let mut shadow: Vec<primecortex_memory::Lesson> = Vec::new();
        let mut stale: Vec<primecortex_memory::Lesson> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for path in paths {
            // T32: a fingerprint probe queries ONLY fingerprint-
            // scoped lessons (never globals), so turn-start fp
            // injection cannot change path/global lesson behaviour.
            let ranked = if primecortex_memory::is_structure_scope(path) {
                guard.lessons_for_fingerprint(path)
            } else {
                guard.lessons_for_scope(path)
            };
            let Ok(ranked) = ranked else {
                continue;
            };
            for lesson in ranked {
                if !allowed.contains(&lesson.trigger) {
                    continue;
                }
                if state.rendered.iter().any(|r| r.id == lesson.id) {
                    continue;
                }
                if state.served_scope_globs.contains(&lesson.scope_glob) {
                    continue;
                }
                if !seen.insert(lesson.id.clone()) {
                    continue;
                }
                // LEARN-2: the triggering path itself matching the
                // scope defeats staleness (fresh-workspace transfer);
                // genuinely gone scopes still log store:stale.
                if !lesson.force
                    && lesson_scope_is_stale_for_trigger(&lesson.scope_glob, cwd, Some(path))
                {
                    stale.push(lesson);
                    continue;
                }
                if lesson.probation
                    && !lesson.force
                    // T32: structure-scoped lessons (fingerprint or
                    // subject) are exempt from the probation
                    // coin-flip — the exact-structure/subject match
                    // is their relevance gate, and fresh sessions
                    // (every bench instance) would otherwise withhold
                    // half of them at random. Attribution and
                    // quarantine still apply after injection.
                    && !primecortex_memory::is_structure_scope(&lesson.scope_glob)
                    && !lesson_probation_admitted(session_id, &lesson.id)
                {
                    shadow.push(lesson);
                    continue;
                }
                let exclude = lesson_exclude_tokens(path, &lesson.scope_glob);
                admitted.push(EligibleLesson { lesson, exclude });
            }
        }
        // Wave 4 dose: 1 rendered lesson per scope event; shadow/stale
        // log rows keep the wider evidence cap. The store guard stays
        // alive for shadow-evidence recording (writes-allowed modes
        // only — a frozen store is never written).
        admitted.truncate(LESSON_INJECTION_TOP_K);
        shadow.truncate(LESSON_SHADOW_LOG_CAP);
        stale.truncate(LESSON_SHADOW_LOG_CAP);
        let shadow_store = self
            .cfg
            .lesson_store_mode
            .allows_writes()
            .then_some(&*guard);
        append_lesson_injections(
            admitted,
            shadow,
            stale,
            self.cfg.lesson_store_mode.is_holdout(),
            LESSON_SCOPE_HEADER,
            dynamic_context,
            injection_plan,
            state,
            shadow_store,
        );
    }

    /// pc16 on-failure lesson injection (Opus Q6.6): lessons whose
    /// normalized error signature matches `raw_error` (the store
    /// normalizes with the pc12 rule; exact tier first, Jaccard near
    /// tier second — see `lessons_for_error`), `on_failure` trigger
    /// only, probation-gated through the same collector discipline
    /// as [`Agent::inject_lessons_for_scope`], at most ONCE per
    /// (normalized signature, turn). Force semantics (pc24) mirror
    /// the scope collector: a `force` lesson matches any failure
    /// query (tier 2 in the store) and bypasses the probation gate
    /// and the stale-scope check (pc25, like the scope collector),
    /// but the `on_failure` trigger filter and budget still apply.
    /// Non-force lessons keep the stale check. The caller gates on real
    /// failures first ([`lesson_error_gate`]); this fn never fires
    /// for read/grep exploration errors. Best effort like every
    /// learning step.
    pub(super) fn inject_lessons_for_error(
        &self,
        session_id: &str,
        raw_error: &str,
        cwd: &str,
        state: &mut LessonTurnState,
        dynamic_context: &mut String,
        injection_plan: &mut Vec<InjectionPlanRow>,
    ) {
        // Off arm (Opus Runde 3): on-failure injection is off too,
        // like an empty store (see `inject_lessons_for_scope`).
        if !self.cfg.lesson_store_mode.allows_injection() {
            return;
        }
        let signature = primecortex_memory::expel::normalize_error_string(raw_error);
        if signature.is_empty() || !state.served_error_signatures.insert(signature) {
            return;
        }
        let Some(store) = &self.cfg.profile_store else {
            return;
        };
        let Ok(guard) = store.lock() else {
            return;
        };
        let Ok(ranked) = guard.lessons_for_error(raw_error) else {
            return;
        };
        let mut admitted: Vec<EligibleLesson> = Vec::new();
        let mut shadow: Vec<primecortex_memory::Lesson> = Vec::new();
        let mut stale: Vec<primecortex_memory::Lesson> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for lesson in ranked {
            if lesson.trigger != primecortex_memory::LessonTrigger::OnFailure {
                continue;
            }
            if state.rendered.iter().any(|r| r.id == lesson.id) {
                continue;
            }
            if state.served_scope_globs.contains(&lesson.scope_glob) {
                continue;
            }
            if !seen.insert(lesson.id.clone()) {
                continue;
            }
            if !lesson.force && lesson_scope_is_stale(&lesson.scope_glob, cwd) {
                stale.push(lesson);
                continue;
            }
            if lesson.probation
                && !lesson.force
                && !primecortex_memory::is_structure_scope(&lesson.scope_glob)
                && !lesson_probation_admitted(session_id, &lesson.id)
            {
                shadow.push(lesson);
                continue;
            }
            // Exclude trigger-context tokens: every path-like token
            // of the raw error (whole token, segments, file name)
            // plus scope-glob segments — the followed proxy must not
            // credit lessons for the error path itself.
            let mut exclude = lesson_exclude_tokens("", &lesson.scope_glob);
            for token in raw_error.split_whitespace() {
                let token = token.trim_matches(|c: char| {
                    matches!(c, '"' | '\'' | '`' | ',' | ';' | ':' | '(' | ')')
                });
                if !token.contains('/') {
                    continue;
                }
                for part in std::iter::once(token).chain(token.split('/')) {
                    let part = part.to_ascii_lowercase();
                    if !part.is_empty() && !exclude.contains(&part) {
                        exclude.push(part);
                    }
                }
            }
            admitted.push(EligibleLesson { lesson, exclude });
        }
        // Wave 4 dose (error events): a second lesson renders only
        // when the first admitted lesson matched the exact
        // error-signature tier (store tier 0: stored normalized
        // signature == this event's normalized signature). Shadow/
        // stale log rows keep the wider evidence cap; the store
        // guard stays alive for shadow recording (writes only).
        let normalized_signature = primecortex_memory::expel::normalize_error_string(raw_error);
        let exact_first = admitted.first().is_some_and(|e| {
            e.lesson.error_signature.as_deref() == Some(normalized_signature.as_str())
        });
        let cap = if exact_first {
            LESSON_INJECTION_TOP_K_ERROR_EXACT
        } else {
            LESSON_INJECTION_TOP_K
        };
        admitted.truncate(cap);
        shadow.truncate(LESSON_SHADOW_LOG_CAP);
        stale.truncate(LESSON_SHADOW_LOG_CAP);
        let shadow_store = self
            .cfg
            .lesson_store_mode
            .allows_writes()
            .then_some(&*guard);
        append_lesson_injections(
            admitted,
            shadow,
            stale,
            self.cfg.lesson_store_mode.is_holdout(),
            LESSON_ERROR_HEADER,
            dynamic_context,
            injection_plan,
            state,
            shadow_store,
        );
    }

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
    pub(super) fn inject_web_lessons_for_browser_result(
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
        let title = super::lessons::discovered_detect::title_from_text(
            &super::lessons::discovered_detect::content_text(content),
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
        let Some(lesson) = ranked.into_iter().find(|l| {
            matches!(
                l.trigger,
                primecortex_memory::LessonTrigger::TaskStart
                    | primecortex_memory::LessonTrigger::FirstTouch
            )
        }) else {
            return;
        };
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

    /// Post-turn learning (best effort, never fails the turn):
    /// reflection ONLY on real signal (see
    /// [`crate::reflect::reflection_needed`]), MemRL recall outcomes
    /// for the memory ids injected this turn, playbook attribution
    /// for the bullets rendered this turn, profile extraction (own
    /// nudge logic) and ExpeL pooling (success/failure only —
    /// neutral turns are not pooled) + ACE curation. Cancelled
    /// turns do none of it (`signal.cancelled` early return).
    ///
    /// With `cfg.reflect_async` the whole pass runs in a spawned
    /// task over cloned handles (provider/store/history) and the
    /// caller never waits; a panicking learning task is caught and
    /// logged, never propagated. Synchronous by default (tests and
    /// deterministic fake mode observe the completed pass).
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn reflect_after_turn(
        &self,
        history: &[Message],
        ctx: &ToolContext,
        signal: crate::reflect::TurnSignal,
        injected_ids: &[String],
        active_playbook_ids: &[String],
        rendered_lessons: &[RenderedLesson],
        lesson_call_log: &[String],
        structure: &crate::agent::lessons::discovered::TurnStructure,
    ) {
        if signal.cancelled {
            return;
        }
        let reflections_store = self.cfg.reflections.clone();
        // Side-call routing (Masterplan 2.3, fixed rule): the side
        // provider, when configured, serves BOTH post-turn side-calls
        // that flow through `run_learning_after_turn` — the Reflector
        // and the ProfileExtractor (which historically share the
        // Reviewer provider). Without one, the Reviewer provider is
        // used exactly as before.
        let reflector_provider = self
            .cfg
            .side_provider
            .clone()
            .or_else(|| self.cfg.reflector_provider.clone());
        let reflector_effort = self.cfg.reflector_reasoning_effort.clone();
        let profile_store = self.cfg.profile_store.clone();
        let counter = Arc::clone(&self.profile_turn_counter);
        let interval = self.cfg.profile_nudge_interval;
        let session_id = ctx.session_id.clone();
        let cwd = ctx.cwd.clone();
        let history_owned = history.to_vec();
        let injected_ids = injected_ids.to_vec();
        let active_playbook_ids = active_playbook_ids.to_vec();
        let rendered_lessons = rendered_lessons.to_vec();
        let lesson_call_log = lesson_call_log.to_vec();
        let lesson_store_mode = self.cfg.lesson_store_mode;
        let costly_success_p50_override = self.cfg.costly_success_p50_override;
        let structure = structure.clone();
        // pc27: tool-definition `mutates` bits for the miner's
        // changing-call classification (built once per turn here,
        // moved into the learning pass; definitions are static
        // per agent).
        let tool_defs_mutates: std::collections::HashMap<String, bool> = self
            .tools
            .definitions()
            .into_iter()
            .map(|d| (d.name.to_ascii_lowercase(), d.mutates))
            .collect();
        if self.cfg.reflect_async {
            tokio::spawn(async move {
                use futures::FutureExt as _;
                let fut = run_learning_after_turn(
                    reflections_store,
                    reflector_provider,
                    reflector_effort,
                    profile_store,
                    counter,
                    interval,
                    session_id,
                    cwd,
                    signal,
                    history_owned,
                    injected_ids,
                    active_playbook_ids,
                    rendered_lessons,
                    lesson_call_log,
                    lesson_store_mode,
                    costly_success_p50_override,
                    tool_defs_mutates,
                    structure,
                );
                if std::panic::AssertUnwindSafe(fut)
                    .catch_unwind()
                    .await
                    .is_err()
                {
                    eprintln!(
                        "primecortex: WARN async post-turn learning panicked; \
                         swallowed (learning is best effort, never control flow)"
                    );
                }
            });
            return;
        }
        run_learning_after_turn(
            reflections_store,
            reflector_provider,
            reflector_effort,
            profile_store,
            counter,
            interval,
            session_id,
            cwd,
            signal,
            history_owned,
            injected_ids,
            active_playbook_ids,
            rendered_lessons,
            lesson_call_log,
            lesson_store_mode,
            costly_success_p50_override,
            tool_defs_mutates,
            structure,
        )
        .await;
    }

    /// Write this provider call's injection-log rows (one
    /// transaction) into the attached session store — called
    /// immediately BEFORE dispatch, so a kill mid-turn leaves the
    /// rows of every dispatched call (crash-safe like the
    /// tool-effect ledger's pending rows). Best effort: no store
    /// attached (`reflections: None`) or an empty plan writes
    /// nothing; a write failure warns on stderr and never fails
    /// the turn (the log is observational, not control flow).
    /// Rows repeat per call by design: the dynamic suffix is
    /// byte-stable within a turn, so step rows differ only in
    /// `step` — credit assignment (Epic E) aggregates by
    /// turn/item. The post-turn Reviewer calls (reflection/profile)
    /// do not carry the suffix and are not logged here.
    pub(super) fn log_turn_injections(
        &self,
        plan: &[(String, String, i64, String, bool)],
        session_id: &str,
        turn_index: i64,
        step: usize,
    ) {
        if plan.is_empty() {
            return;
        }
        let Some(store) = &self.cfg.reflections else {
            return;
        };
        let step = i64::try_from(step).unwrap_or(i64::MAX);
        let rows: Vec<crate::session_store::TurnInjection> = plan
            .iter()
            .map(|(kind, item_id, chars, provenance, included)| {
                crate::session_store::TurnInjection {
                    seq: 0,
                    session_id: session_id.to_owned(),
                    turn_index,
                    step,
                    kind: kind.clone(),
                    item_id: item_id.clone(),
                    chars: *chars,
                    provenance: provenance.clone(),
                    included: *included,
                    created_at: 0,
                }
            })
            .collect();
        if let Err(e) = store.record_turn_injections(&rows) {
            eprintln!("primecortex: WARN turn injection log write failed (continuing): {e}");
        }
    }
}
