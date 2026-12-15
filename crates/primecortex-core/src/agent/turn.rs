//! The turn loop: [`Agent::run_turn`] and its cancellable/media variants.

use futures::StreamExt;
use primecortex_provider::{
    CompletionRequest, ProviderEvent, canonical_finish_reason, malformed_arguments_detail,
};
use primecortex_tools::ToolContext;
use primecortex_types::{ContentPart, Message};
use tokio_util::sync::CancellationToken;

use std::sync::Arc;

use super::*;

impl Agent {
    /// Run one user turn against `history` (mutated in place with the new
    /// user message, assistant replies and tool results).
    ///
    /// Uncancellable wrapper: delegates to [`Agent::run_turn_cancellable`]
    /// with a token that never fires. Existing callers/tests are unchanged.
    pub async fn run_turn(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
    ) -> Result<TurnOutcome> {
        self.run_turn_cancellable(history, user_text, ctx, CancellationToken::new())
            .await
    }

    /// Run one user turn that honours `cancel` while streaming, while
    /// waiting for approval and while dispatching tools.
    ///
    /// On cancellation the partial turn is already in `history` (user
    /// message, any assistant parts and finished tool results; the
    /// in-flight tool call gets an error result so the history stays
    /// well-formed for resume) and the outcome reports
    /// `cancelled: true`.
    pub async fn run_turn_cancellable(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        self.run_turn_cancellable_with_media(history, user_text, Vec::new(), ctx, cancel)
            .await
    }

    /// Run one cancellable user turn that may also carry routed multimodal
    /// parts (`ContentPart::Media` or extracted document text) alongside the
    /// user's prompt. When `extra_parts` is empty, behaves identically to
    /// [`Agent::run_turn_cancellable`] (zero solo token overhead).
    pub async fn run_turn_cancellable_with_media(
        &self,
        history: &mut Vec<Message>,
        user_text: impl Into<String>,
        extra_parts: Vec<ContentPart>,
        ctx: &ToolContext,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        // Session-start context (SOUL.md first) + personality prefix
        // shape the system prompt for this turn; `@`-references in the
        // user text expand inline before the model sees them. Both are
        // cwd-scoped and failure-tolerant (missing files = no context).
        let user_text = user_text.into();
        let context = crate::context::collect_context_files(&ctx.cwd);
        let system = crate::context::effective_system_prompt(
            &self.cfg.personality,
            &self.cfg.system,
            &context,
        );
        let expanded = crate::context::expand_at_references(&user_text, &ctx.cwd, None).await;
        let turn_user_text = expanded.clone();
        if extra_parts.is_empty() {
            history.push(Message::user(expanded));
        } else {
            let mut parts = Vec::with_capacity(1 + extra_parts.len());
            if !expanded.is_empty() {
                parts.push(ContentPart::Text { text: expanded });
            }
            parts.extend(extra_parts);
            history.push(Message::user_with_parts(parts));
        }
        // Lethal-trifecta provenance for this turn (guardrails.rs):
        // seeded from the history just extended (user session history
        // = private; prior untrusted tool results stay untrusted) and
        // marked private whenever profile/memory/context material is
        // rendered into the system prompt below.
        // Playbook freshness: reload from the store at turn start when
        // one is attached (the attach-time snapshot goes stale in long
        // sessions as the curator/reflector rewrite bullets). A
        // successful load — even an empty playbook — wins over the
        // snapshot; only a lock/load failure falls back to it.
        let playbook_entries: Option<Vec<primecortex_memory::PlaybookEntry>> =
            match &self.cfg.profile_store {
                Some(store) => match store.lock() {
                    Ok(guard) => primecortex_memory::load_playbook(&guard)
                        .ok()
                        .or_else(|| self.cfg.playbook.clone()),
                    Err(_) => self.cfg.playbook.clone(),
                },
                None => self.cfg.playbook.clone(),
            };
        // Bullet ids actually rendered this turn are derived from
        // the injection plan further below (only budget-included
        // bullets are attributed at turn end).
        let mut provenance = crate::guardrails::TurnProvenance::from_history(history, &ctx.cwd);
        if !context.files.is_empty()
            || self.cfg.profile_store.is_some()
            || self.cfg.reflections.is_some()
            || playbook_entries.as_ref().is_some_and(|v| !v.is_empty())
        {
            provenance.mark_private();
        }
        // Dynamic learning context (ACE playbook, Voyager skills,
        // Reflexion buffer, profile preferences) is NOT written into
        // the stable system prompt: it changes between turns (skill
        // picks, new reflections) and would bust the cached system
        // prefix. It is injected transiently per provider call as a
        // suffix of this turn's user message in the request clone
        // (see `inject_dynamic_context`); `system` above stays
        // personality + context files only, byte-stable per cwd.
        // Learned-context candidates + hard budget (see
        // `MAX_LEARNED_CONTEXT_CHARS`): each section first yields
        // candidate items in priority order (preferences > skills >
        // recall > harness notes/playbook > reflections); the
        // planner allocates the budget atomically per item, included
        // subsets render through the SAME section renderers as
        // before, and the final include flags drive the per-call
        // injection log (dropped items logged `included = false`).
        // Renderer caps binding BELOW the global budget (prefs
        // 2_000, reflections 4_000, playbook 8_000) pre-filter the
        // candidates by simulating their renderer, so an item is a
        // candidate only when its renderer would actually emit it.
        let mut candidates: Vec<InjectionCandidate> = Vec::new();
        // -- Skills (Voyager top-3, progressive disclosure) --
        // Picked+scored exactly as before (top-3 active skills for
        // this prompt in the session cwd); rendering happens after
        // budget planning from the included subset. No match (or a
        // poisoned registry lock) renders nothing — bit-stable.
        let mut skills_scored: Vec<(primecortex_types::Skill, f32)> = Vec::new();
        if let Some(registry) = &self.cfg.skill_registry
            && let Ok(guard) = registry.lock()
        {
            let picked = guard.top_skills_hybrid(&user_text, Some(&ctx.cwd), 3, None);
            if !picked.is_empty() {
                let scores: std::collections::BTreeMap<String, f32> = guard
                    .scores_for_project(&user_text, Some(&ctx.cwd))
                    .into_iter()
                    .collect();
                skills_scored = picked
                    .into_iter()
                    .map(|sk| {
                        let score = scores.get(&sk.name).copied().unwrap_or(0.0);
                        (sk, score)
                    })
                    .collect();
            }
        }
        // Preference candidates (highest priority) are collected
        // separately because the skills pick above runs first in
        // code; they are concatenated into `candidates` FIRST below
        // so the vec order stays the priority order.
        let mut pref_candidates: Vec<InjectionCandidate> = Vec::new();
        let mut prefs_entries: Vec<primecortex_types::MemoryEntry> = Vec::new();
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
            && let Ok(prefs) = guard.recall("", 100)
        {
            let all: Vec<primecortex_types::MemoryEntry> = prefs
                .into_iter()
                .filter(|e| e.kind == primecortex_types::MemoryKind::Preference)
                .take(MAX_PROFILE_PREFS_IN_PROMPT)
                .collect();
            // Simulate `render_profile_preferences`: header, then
            // `- {text}` lines while the byte total stays ≤ cap
            // (break BEFORE the line that would overflow).
            let mut out_len = "\n\n## User profile preferences\n".len();
            for e in all {
                let line = format!("- {}\n", e.text);
                if out_len + line.len() > crate::profile::MAX_PROFILE_PROMPT_CHARS {
                    break;
                }
                out_len += line.len();
                pref_candidates.push(InjectionCandidate {
                    kind: "preference",
                    item_id: e.id.to_string(),
                    provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                    chars: line.chars().count(),
                });
                prefs_entries.push(e);
            }
        }
        candidates.extend(pref_candidates);
        let skills_start = candidates.len();
        for (idx, (skill, score)) in skills_scored.iter().enumerate() {
            // Mirror `render_turn_skills`: description line capped at
            // 240 chars (that const is private to the skills crate);
            // the top-1 skill above the full-text threshold also
            // carries its instructions, bounded by the renderer's
            // own section cap.
            let desc: String = skill.description.chars().take(240).collect();
            let line = format!("- {} (score {score:.2}): {}\n", skill.name, desc.trim());
            let mut chars = line.chars().count();
            if idx == 0 && *score >= primecortex_skills::TURN_SKILLS_FULL_TEXT_THRESHOLD {
                let header = "\n\n## Relevant skills\n".chars().count();
                let body_budget =
                    primecortex_skills::TURN_SKILLS_MAX_CHARS.saturating_sub(header + chars);
                chars += skill.instructions.chars().count().min(body_budget);
            }
            candidates.push(InjectionCandidate {
                kind: "skill",
                item_id: skill.name.clone(),
                provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                chars,
            });
        }
        // -- Reflections (lowest priority; Reflexion buffer) --
        // Collected separately and appended LAST (after recall and
        // playbook candidates below) to keep the candidate vec in
        // strict priority order.
        let mut reflection_meta: Vec<InjectionCandidate> = Vec::new();
        let mut reflection_candidates: Vec<crate::reflect::Reflection> = Vec::new();
        if let Some(store) = &self.cfg.reflections
            && let Ok(recent) =
                crate::reflect::recent_reflections_for_prompt(store, &ctx.session_id)
        {
            // Mirror `render_reflections`: last <=3 entries, break
            // once the byte total reaches the cap (that entry still
            // renders). Reflections carry no store id, so the log id
            // is a synthetic content hash (stable across turns).
            let take = recent.len().min(crate::reflect::MAX_REFLECTIONS_IN_PROMPT);
            let subset = &recent[recent.len() - take..];
            let mut out_len = "\n\n## Reflections from earlier turns\n".len();
            for r in subset {
                let line = format!("- [{}] {}\n", r.trigger.label(), r.text);
                out_len += line.len();
                reflection_meta.push(InjectionCandidate {
                    kind: "reflection",
                    item_id: synthetic_injection_id(
                        "reflection",
                        &format!(
                            "{}|{}|{}|{}",
                            r.session_id,
                            r.created_at,
                            r.trigger.label(),
                            r.text
                        ),
                    ),
                    provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                    chars: line.chars().count(),
                });
                reflection_candidates.push(r.clone());
                if out_len >= crate::reflect::MAX_REFLECTION_CHARS {
                    break;
                }
            }
        }
        // Memory recall (MemRL loop, first half): the top-3 relevant
        // Fact/Lesson entries for this prompt are candidates for the
        // dynamic suffix; the ids of the BUDGET-INCLUDED ones are
        // remembered and rewarded/penalised at turn end via
        // `record_memory_outcome` (second half, in the learning
        // pass) — an item the budget dropped never renders, so it
        // must not earn outcome credit either. Best effort: store
        // error / poisoned lock / no FTS hit yields no candidates
        // and never fails the turn.
        let recall_start = candidates.len();
        let mut picked_hits = Vec::new();
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
        {
            let query =
                primecortex_memory::RecallQuery::at(&user_text, chrono::Utc::now().timestamp());
            if let Ok(hits) = guard.recall_scored(&query, 12) {
                picked_hits = hits
                    .into_iter()
                    .filter(|h| {
                        matches!(
                            h.entry.kind,
                            primecortex_types::MemoryKind::Fact
                                | primecortex_types::MemoryKind::Lesson
                                | primecortex_types::MemoryKind::Preference
                                | primecortex_types::MemoryKind::Procedure
                        )
                    })
                    .take(5)
                    .collect();
            }
        }
        for hit in &picked_hits {
            candidates.push(InjectionCandidate {
                kind: "recall",
                item_id: hit.entry.id.to_string(),
                provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                chars: format!("- {}\n", hit.entry.text).chars().count(),
            });
        }
        // State-based retrieval, point (a) turn start: prior pool
        // episodes in a similar *state* (same repo id from the cwd,
        // paths named in the prompt, task-token overlap) ride in
        // the recall slot of the dynamic suffix as budgeted
        // candidates (kind `state_recall`, after plain recall in
        // priority) — slug equality is NOT required (the slug stays
        // only the pool-pairing fallback). Best effort: a poisoned
        // lock / store error yields no candidates.
        let mut state_hit_entries: Vec<primecortex_types::MemoryEntry> = Vec::new();
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
        {
            let query_signature = primecortex_memory::expel::StateSignature {
                repo_id: primecortex_memory::expel::normalize_repo_id(&ctx.cwd),
                touched_paths: paths_mentioned_in_text(&user_text, &ctx.cwd),
                error_class: String::new(),
                normalized_errors: Vec::new(),
            };
            let hits = primecortex_memory::expel::retrieve_at_start(
                &guard,
                &user_text,
                &query_signature,
                3,
            );
            for hit in hits {
                let collapsed: String = hit
                    .text
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .chars()
                    .take(300)
                    .collect();
                candidates.push(InjectionCandidate {
                    kind: "state_recall",
                    item_id: hit.id.to_string(),
                    provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                    chars: format!("- {collapsed}\n").chars().count(),
                });
                state_hit_entries.push(hit);
            }
        }
        let state_recall_start = recall_start + picked_hits.len();
        // Harness prompt notes share the playbook block's budget
        // slot (they are operator/harness-authored rules, rendered
        // in the user suffix like every dynamic block) and rank
        // just before the playbook bullets they historically
        // prefixed. Their origin is neither store-persisted nor
        // model-generated, hence the `heuristic` provenance label.
        let harness_notes_text: Option<String> = match &self.cfg.harness_notes {
            Some(notes) if !notes.trim().is_empty() => Some(notes.clone()),
            _ => None,
        };
        let harness_idx = harness_notes_text.as_ref().map(|notes| {
            let idx = candidates.len();
            candidates.push(InjectionCandidate {
                kind: "harness_notes",
                item_id: "harness_notes".to_owned(),
                provenance: crate::session_store::INJECTION_PROVENANCE_HEURISTIC,
                chars: notes.chars().count(),
            });
            idx
        });
        // Playbook bullets (ACE), simulating `render_playbook`'s
        // grouping + byte cap (break AFTER the crossing bullet).
        let playbook_start = candidates.len();
        let mut playbook_candidates: Vec<primecortex_memory::PlaybookEntry> = Vec::new();
        if let Some(entries) = &playbook_entries {
            let mut out_len = "\n\n## Playbook (evolving lessons)\n".len();
            let mut last_heading = String::new();
            for e in entries {
                let mut chars = 0usize;
                let mut bytes = 0usize;
                if e.heading != last_heading {
                    if !e.heading.is_empty() {
                        let heading_line = format!("\n### {}\n", e.heading);
                        chars += heading_line.chars().count();
                        bytes += heading_line.len();
                    }
                    last_heading = e.heading.clone();
                }
                let line = format!("- {}\n", e.bullet);
                chars += line.chars().count();
                bytes += line.len();
                out_len += bytes;
                candidates.push(InjectionCandidate {
                    kind: "playbook",
                    item_id: if e.id.is_empty() {
                        synthetic_injection_id("playbook", &format!("{}|{}", e.heading, e.bullet))
                    } else {
                        e.id.clone()
                    },
                    provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                    chars,
                });
                playbook_candidates.push(e.clone());
                if out_len > primecortex_memory::PLAYBOOK_MAX_CHARS {
                    break;
                }
            }
        }
        // Passive cross-session transcript recall: query SQLite FTS5 over prior sessions'
        // user messages using distinctive terms from the prompt so even casually mentioned
        // facts (where the model never called `memory.add`) are surfaced in <1ms.
        let session_recall_start = candidates.len();
        let mut session_recall_snippets: Vec<String> = Vec::new();
        if let Some(sess_store) = &self.cfg.reflections {
            let terms = extract_session_recall_terms(&user_text);
            let mut seen_keys = std::collections::HashSet::new();
            for term in terms {
                if session_recall_snippets.len() >= 4 {
                    break;
                }
                if let Ok(hits) =
                    sess_store.search_messages(&term, 4, Some(&[primecortex_types::Role::User]))
                {
                    for hit in hits {
                        if hit.session_id.to_string() == ctx.session_id {
                            continue;
                        }
                        if !seen_keys.insert((hit.session_id, hit.message_id)) {
                            continue;
                        }
                        let collapsed: String = hit
                            .snippet
                            .split_whitespace()
                            .collect::<Vec<_>>()
                            .join(" ")
                            .chars()
                            .take(380)
                            .collect();
                        if collapsed.is_empty() {
                            continue;
                        }
                        candidates.push(InjectionCandidate {
                            kind: "session_recall",
                            item_id: synthetic_injection_id("session_recall", &collapsed),
                            provenance: crate::session_store::INJECTION_PROVENANCE_STORE,
                            chars: format!("- {collapsed}\n").chars().count(),
                        });
                        session_recall_snippets.push(collapsed);
                        if session_recall_snippets.len() >= 4 {
                            break;
                        }
                    }
                }
            }
        }
        // Reflections last (lowest priority).
        let reflections_start = candidates.len();
        candidates.append(&mut reflection_meta);
        // Hard budget allocation (priority order = candidate order),
        // then render the included subsets through the SAME section
        // renderers as before. The fit loop guarantees the ASSEMBLED
        // total (shared section headers included) never exceeds the
        // hard cap: per-item estimates exclude headers, so a
        // re-render surprise (e.g. a skills full-text shift after
        // the top-1 skill was dropped) can still overflow by a few
        // chars — drop the lowest-priority included item and
        // re-render until it fits. The final flags are what gets
        // logged, so log and prompt always agree.
        let mut included_flags = plan_injection_budget(&candidates, MAX_LEARNED_CONTEXT_CHARS);
        let build_dynamic = |flags: &[bool]| -> String {
            let prefs_block = crate::profile::render_profile_preferences(
                &prefs_entries
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| flags[*i])
                    .map(|(_, e)| e.clone())
                    .collect::<Vec<_>>(),
            );
            let skills_block = primecortex_skills::render_turn_skills(
                &skills_scored
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| flags[skills_start + *i])
                    .map(|(_, s)| s.clone())
                    .collect::<Vec<_>>(),
            );
            let mut recall_block = String::new();
            let chosen: Vec<_> = picked_hits
                .iter()
                .enumerate()
                .filter(|(i, _)| flags[recall_start + *i])
                .collect();
            if !chosen.is_empty() {
                recall_block.push_str("\n\n## Relevant memory\n");
                for (_, hit) in chosen {
                    recall_block.push_str(&format!("- {}\n", hit.entry.text));
                }
            }
            // State-retrieval hits (turn-start point (a)) ride the
            // budgeted recall slot under their own header.
            let state_chosen: Vec<_> = state_hit_entries
                .iter()
                .enumerate()
                .filter(|(i, _)| flags[state_recall_start + *i])
                .collect();
            if !state_chosen.is_empty() {
                recall_block.push_str("\n\n## Prior episodes in a similar state\n");
                for (_, hit) in state_chosen {
                    let collapsed: String = hit
                        .text
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .chars()
                        .take(300)
                        .collect();
                    recall_block.push_str(&format!("- {collapsed}\n"));
                }
            }
            let session_chosen: Vec<_> = session_recall_snippets
                .iter()
                .enumerate()
                .filter(|(i, _)| flags[session_recall_start + *i])
                .collect();
            if !session_chosen.is_empty() {
                recall_block.push_str("\n\n## Relevant prior session mentions\n");
                for (_, text) in session_chosen {
                    recall_block.push_str(&format!("- {text}\n"));
                }
            }
            let playbook_included: Vec<primecortex_memory::PlaybookEntry> = playbook_candidates
                .iter()
                .enumerate()
                .filter(|(i, _)| flags[playbook_start + *i])
                .map(|(_, e)| e.clone())
                .collect();
            let mut playbook_block = primecortex_memory::render_playbook(&playbook_included);
            if let (Some(hi), Some(notes)) = (harness_idx, &harness_notes_text)
                && flags[hi]
            {
                playbook_block = format!("{notes}{playbook_block}");
            }
            let reflections_block = crate::reflect::render_reflections(
                &reflection_candidates
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| flags[reflections_start + *i])
                    .map(|(_, r)| r.clone())
                    .collect::<Vec<_>>(),
            );
            assemble_dynamic_context(
                &prefs_block,
                &skills_block,
                &recall_block,
                &playbook_block,
                &reflections_block,
            )
        };
        let mut dynamic_context = build_dynamic(&included_flags);
        while dynamic_context.chars().count() > MAX_LEARNED_CONTEXT_CHARS {
            let Some(drop_idx) = included_flags.iter().rposition(|f| *f) else {
                break;
            };
            included_flags[drop_idx] = false;
            dynamic_context = build_dynamic(&included_flags);
        }
        // Attribution lists follow the FINAL flags: only items that
        // actually rendered earn outcome credit at turn end (helpful
        // on verified success, harmful on failure).
        let mut injected_memory_ids: Vec<String> = picked_hits
            .iter()
            .enumerate()
            .filter(|(i, _)| included_flags[recall_start + *i])
            .map(|(_, h)| h.entry.id.to_string())
            .collect();
        let active_playbook_ids: Vec<String> = playbook_candidates
            .iter()
            .enumerate()
            .filter(|(i, e)| included_flags[playbook_start + *i] && !e.id.is_empty())
            .map(|(_, e)| e.id.clone())
            .collect();
        // Per-call injection-log template (kind, item_id, chars,
        // provenance, included) — materialized with turn/step at
        // every provider call via `log_turn_injections`. Empty when
        // the turn has no learned-context candidates at all.
        let mut injection_plan: Vec<InjectionPlanRow> = candidates
            .iter()
            .zip(&included_flags)
            .map(|(c, included)| {
                (
                    c.kind.to_owned(),
                    c.item_id.clone(),
                    i64::try_from(c.chars).unwrap_or(i64::MAX),
                    c.provenance.to_owned(),
                    *included,
                )
            })
            .collect();
        // pc16 lesson state for this turn (first-touch / on-failure
        // injections append plan rows + dynamic-suffix blocks
        // mid-turn; see `inject_lessons_for_scope`).
        let mut lesson_state = LessonTurnState::default();
        let mut lesson_call_log: Vec<String> = Vec::new();
        // pc16 turn-start point: `task_start` lessons scoped to
        // paths named in the prompt ride the tail of the dynamic
        // suffix from the first provider call (probation-gated,
        // ≤400 chars, kind `lesson` in the plan). Scope beyond
        // prompt-named paths is only known once tools touch it —
        // that is the first-touch point in the loop below.
        let prompt_paths = paths_mentioned_in_text(&user_text, &ctx.cwd);
        if !prompt_paths.is_empty() {
            self.inject_lessons_for_scope(
                &ctx.session_id,
                &prompt_paths,
                &[primecortex_memory::LessonTrigger::TaskStart],
                &ctx.cwd,
                &mut lesson_state,
                &mut dynamic_context,
                &mut injection_plan,
            );
        }
        self.hooks.session_start(&ctx.session_id);
        let turn_start_dynamic_len = dynamic_context.len();
        let mut sent_annex_offset = turn_start_dynamic_len;
        let mut mid_turn_annexes: Vec<(usize, String)> = Vec::new();
        let mut all_text = String::new();
        let mut tools_run: Vec<String> = Vec::new();
        // Per-turn learning signal inputs: any error tool result this
        // turn (denied/blocked/malformed/nudged/failed dispatch) and
        // a user correction opening the turn.
        let user_correction = crate::reflect::is_user_correction(&user_text);
        let mut turn_tool_error = false;
        // Costly-success inputs (pc12): a loop-guard NUDGE (the turn
        // may still finish cleanly) vs a genuine tool error that the
        // episode recovered from. The nudge branch below sets only
        // `loop_guard_nudged`; every other error site sets
        // `recovered_tool_error` alongside `turn_tool_error`.
        let mut loop_guard_nudged = false;
        let mut recovered_tool_error = false;
        // State retrieval, point (b) on-error: fired once, at the
        // first tool error of the turn; `turn_touched_paths` feeds
        // its query signature (paths from tool arguments seen so
        // far this turn).
        let mut state_on_error_done = false;
        let mut turn_touched_paths: Vec<String> = Vec::new();
        // Tool-effect ledger coordinates for this turn: the turn index
        // is the 1-based count of user messages in the transcript
        // (current user message included, captured once here so
        // mid-turn compaction cannot renumber in-flight effects); the
        // per-turn counter numbers mutating dispatches 0..n. Together
        // with the session id they form the deterministic effect key
        // `session:turn:index` — a post-crash retry of this same turn
        // (transcript restored to its pre-turn state) regenerates the
        // same keys and is refused instead of re-executing.
        let ledger_turn_index =
            i64::try_from(history.iter().filter(|m| m.role == Role::User).count())
                .unwrap_or(i64::MAX);
        let mut ledger_call_index: i64 = 0;
        let mut last_call_sig: Option<(String, String)> = None;
        let mut repeats = 0usize;
        // Loop guard: per-turn count of identical (tool name,
        // canonical-arguments hash) calls across ALL steps/batches
        // of this turn (not only consecutive ones like `repeats`).
        let mut loop_counts: std::collections::HashMap<(String, u64), usize> =
            std::collections::HashMap::new();
        // Stall detection (Masterplan 2.6): progress tracker fed by
        // `finish_tool_result` for every result of every step and
        // judged at each step end. Runs AFTER the unchanged
        // identical-call loop guard (which is evaluated in Phase 1
        // of each batch, before any dispatch).
        let mut stall_tracker = StallTracker::new();
        // Stall shadow accounting (Opus Runde 3): would-trigger
        // facts for this turn (shadow mode only; stay `false` in
        // active mode and on every early-return path before a
        // trigger fired).
        let mut stall_would_nudge = false;
        let mut stall_would_abort = false;
        // MemGPT paging tools (`memory.page_*`) are rich-only: under
        // minimal/bash-only paging stays off entirely instead of
        // swapping pages out that the model could never page back in.
        let paging_budget = if matches!(
            self.cfg.profile,
            HarnessProfile::Rich | HarnessProfile::Smart
        ) {
            self.cfg.paging_budget
        } else {
            None
        };
        let mut usage = UsageAccounting::new();
        // Prompt-cache keepalive (Masterplan 1.3): wall time of the
        // last provider touch (turn start, then every finished model
        // stream and every keepalive). Long tool executions push the
        // next pre-call check over the threshold.
        let mut last_provider_touch = std::time::Instant::now();
        // Config hash frozen at turn start (Opus Runde 3): snapshot
        // hash + toolset + mode/budgets as of NOW, stamped into
        // every step fact of this turn. Under ReadWrite the store
        // may move during the turn; the trace asserts the start.
        let turn_config_hash = self.config_hash();

        for step in 0..self.cfg.guardrails.max_steps {
            if cancel.is_cancelled() {
                let steps = step;
                self.notify_sink(history, ctx, steps)?;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps,
                    finished_cleanly: false,
                    usage: usage.usage(),
                    cancelled: true,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                });
            }
            // Live mid-turn user steering: drain any messages queued while
            // tools or earlier steps ran and append them to the history
            // before the next model step.
            if let Some(q) = &self.steer_queue
                && let Ok(mut guard) = q.lock()
            {
                while let Some(steer_text) = guard.pop_front() {
                    let trimmed = steer_text.trim();
                    if !trimmed.is_empty() {
                        history.push(Message::user(format!("[USER STEERING] {trimmed}")));
                        if let Some(obs) = &self.observer {
                            obs.on_steer_applied(trimmed);
                        }
                    }
                }
            }
            // MemGPT paging first (explicit, reversible): swap oldest
            // non-head pages out as stubs to fit the budget, BEFORE
            // the irreversible compaction fold below. `history` itself
            // stays verbatim (the durable copy); only the request
            // rendering is paged (see `req` construction).
            let mut paged_request_history: Option<Vec<Message>> = None;
            if let Some(budget) = paging_budget {
                let size = if self.cfg.page_size == 0 {
                    crate::paging::DEFAULT_PAGE_SIZE
                } else {
                    self.cfg.page_size
                };
                let mut paged = crate::paging::PagedHistory::pageify(history, size);
                // Preserve prior page_out decisions across steps when
                // the page ids still line up (same history prefix).
                if let Ok(guard) = self.paged_state.lock()
                    && let Some(prev) = guard.as_ref()
                {
                    for prev_page in prev.pages() {
                        if prev_page.status == crate::paging::PageStatus::Out
                            && paged.get(&prev_page.id).is_some()
                        {
                            let _ = paged.page_out(&prev_page.id);
                        }
                    }
                }
                paged.page_out_to_fit(budget);
                paged_request_history = Some(paged.render());
                if let Ok(mut guard) = self.paged_state.lock() {
                    *guard = Some(paged);
                }
            }
            // Service compaction first (real summary over the token
            // budget, fail-safe truncation inside the Compactor), then
            // the hook-driven legacy path for message-count pressure.
            // Both are pre-model-call hooks; post_compact observes each.
            // Side-call routing (2.3): `effective_compactor` swaps in
            // the side provider when one is configured; the 60%
            // trigger check itself is compaction policy (2.4) and
            // reads the attached service's config either way.
            if self
                .compactor
                .as_ref()
                .is_some_and(|c| c.config().over_budget(history))
                && let Some(compactor) = self.effective_compactor()
            {
                let before = history.len();
                let outcome = compactor
                    .compact_if_needed_cancellable(std::mem::take(history), &cancel)
                    .await;
                *history = outcome.history;
                self.hooks.post_compact(before, history.len());
            }
            // Optional hook-driven compaction before each model call.
            if let Some(target) = self.hooks.pre_compact(history.len()) {
                let before = history.len();
                let compacted = crate::compaction::compact(std::mem::take(history), target);
                *history = compacted;
                self.hooks.post_compact(before, history.len());
            }
            if let HookVerdict::Block { reason } = self.hooks.pre_model_call(step, history.len()) {
                let err = PrimeCortexError::PermissionDenied(format!(
                    "model call blocked by hook: {reason}"
                ));
                self.hooks.on_error(&err);
                return Err(err);
            }
            let mut request_messages = paged_request_history
                .clone()
                .unwrap_or_else(|| history.clone());
            inject_dynamic_context(
                &mut request_messages,
                &dynamic_context[..turn_start_dynamic_len],
                &turn_user_text,
            );
            inject_mid_turn_annexes(
                &mut request_messages,
                &mid_turn_annexes,
                paged_request_history.is_some(),
            );
            // Keep only the single latest browser screenshot in memory/context and promote it
            // to native `ContentPart::Media` so EVERY provider wire (OpenAI Chat/Responses,
            // Anthropic, Gemini, Vertex AI, Azure AI Foundry, Bedrock) renders crisp vision
            // without sending ~100KB of raw base64 text or accumulating old frames.
            prune_old_tool_vision_urls(history);
            promote_latest_tool_vision_to_media(&mut request_messages);
            let mut defs = self.tools.definitions();
            if paging_budget.is_some() {
                defs.extend(crate::paging::page_tool_definitions());
            }
            let req = CompletionRequest {
                system: system.clone(),
                messages: request_messages,
                tools: defs.clone(),
                reasoning_effort: self.cfg.reasoning_effort.clone(),
                max_tokens: None,
                response_format: None,
            };
            // Per-call injection log: one transaction BEFORE the
            // provider dispatch below (skipped when this turn has
            // no learned-context candidates). A cancel that wins
            // the race right after this point can leave rows for a
            // call that never dispatched — accepted, documented in
            // `log_turn_injections`.
            // pc16: lessons appended since the last call ride THIS
            // request — stamp their first-sent tool-call index now
            // (only later calls can earn followed credit).
            for rendered in &mut lesson_state.rendered {
                if rendered.sent_at_call.is_none() {
                    rendered.sent_at_call = Some(lesson_call_log.len());
                }
            }
            if !cancel.is_cancelled() {
                self.log_turn_injections(&injection_plan, &ctx.session_id, ledger_turn_index, step);
            }
            // Cache keepalive (Masterplan 1.3, opt-in): if the tools of
            // the previous step kept the provider untouched past the
            // threshold, renew the prompt-cache TTL with one minimal
            // request on the step's own prefix before the real call.
            // Default off — see `CACHE_KEEPALIVE_THRESHOLD`.
            if !cancel.is_cancelled()
                && cache_keepalive_due(
                    self.cache_keepalive_enabled,
                    self.provider.prompt_cache_enabled(),
                    last_provider_touch.elapsed(),
                    self.cache_keepalive_threshold,
                )
            {
                // No touch reset needed here: the real model stream
                // below resets the clock when it finishes (and every
                // early-return path ends the turn anyway).
                self.send_cache_keepalive(&req, &cancel).await;
            }
            let model_call_started = std::time::Instant::now();
            type SpeculativeHandle =
                tokio::task::JoinHandle<(primecortex_types::ToolOutput, std::time::Duration)>;
            const MAX_MID_STREAM_RETRIES: u32 = 2;
            let mut stream_attempt: u32 = 0;
            let (
                turn_text,
                calls,
                thought_signatures,
                finish_reason,
                saw_done,
                step_input_tokens,
                step_output_tokens,
                step_cache_read_tokens,
                step_cache_creation_tokens,
                cancelled_mid_stream,
                speculative_handles,
                pre_hook_verdicts,
            ) = loop {
                let mut stream = match tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    opened = self.provider.stream(req.clone()) => Some(opened),
                } {
                    Some(Ok(stream)) => stream,
                    Some(Err(e)) => {
                        if stream_attempt < MAX_MID_STREAM_RETRIES
                            && primecortex_provider::retry::is_retryable(&e)
                            && !cancel.is_cancelled()
                        {
                            let backoff_ms = 800u64 * (1u64 << stream_attempt);
                            stream_attempt += 1;
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {}
                                _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                            }
                            if !cancel.is_cancelled() {
                                continue;
                            }
                        }
                        // Persist all prior completed steps before returning the error so
                        // long multi-step turns (e.g. 70+ steps) are never lost on a provider outage.
                        let _ = self.notify_sink(history, ctx, step);
                        self.hooks.on_error(&e);
                        return Err(e);
                    }
                    None => {
                        self.notify_sink(history, ctx, step)?;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step,
                            finished_cleanly: false,
                            usage: usage.usage(),
                            cancelled: true,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                        });
                    }
                };
                let mut turn_text = String::new();
                let mut calls: Vec<ToolCall> = Vec::new();
                let mut thought_signatures: Vec<(String, Option<String>)> = Vec::new();
                let mut finish_reason = String::new();
                let mut saw_done = false;
                let mut step_input_tokens: Option<u32> = None;
                let mut step_output_tokens: Option<u32> = None;
                let mut step_cache_read_tokens: Option<u32> = None;
                let mut step_cache_creation_tokens: Option<u32> = None;
                let mut cancelled_mid_stream = false;
                let mut speculative_open = true;
                let mut speculative_in_flight = 0usize;
                let mut speculative_handles: Vec<Option<SpeculativeHandle>> = Vec::new();
                let mut pre_hook_verdicts: Vec<Option<HookVerdict>> = Vec::new();
                let mut stream_loop_counts = loop_counts.clone();
                let mut stream_provenance = provenance;
                let mut stream_last_sig = last_call_sig.clone();
                let mut stream_repeats = repeats;
                let mut retry_this_stream = false;
                while let Some(event) = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    next = stream.next() => next,
                } {
                    let event = match event {
                        Ok(e) => e,
                        Err(e) => {
                            for h in speculative_handles.drain(..).flatten() {
                                h.abort();
                            }
                            if stream_attempt < MAX_MID_STREAM_RETRIES
                                && primecortex_provider::retry::is_retryable(&e)
                                && !cancel.is_cancelled()
                            {
                                let backoff_ms = 800u64 * (1u64 << stream_attempt);
                                stream_attempt += 1;
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => {}
                                    _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                                }
                                if !cancel.is_cancelled() {
                                    retry_this_stream = true;
                                    break;
                                }
                            }
                            let _ = self.notify_sink(history, ctx, step);
                            self.hooks.on_error(&e);
                            return Err(e);
                        }
                    };
                    usage.observe(&event);
                    match event {
                        ProviderEvent::TextDelta(t) => {
                            if let Some(observer) = &self.observer {
                                observer.on_text_delta(&t);
                            }
                            turn_text.push_str(&t);
                        }
                        ProviderEvent::ThinkingDelta(t) => {
                            if let Some(observer) = &self.observer {
                                observer.on_thinking_delta(&t);
                            }
                        }
                        ProviderEvent::ThoughtSignature {
                            signature,
                            tool_call_id,
                        } => {
                            thought_signatures.push((signature, tool_call_id));
                        }
                        ProviderEvent::ToolCall(c) => {
                            let call = ToolCall {
                                id: c.id,
                                name: c.name,
                                arguments: c.arguments,
                            };
                            let mut spawned = None;
                            let mut cached_hook = None;
                            if speculative_open
                                && speculative_in_flight < MAX_PARALLEL_TOOL_CONCURRENCY
                                && !cancel.is_cancelled()
                                && malformed_arguments_detail(&call.arguments).is_none()
                            {
                                let sig = (call.name.clone(), call.arguments.to_string());
                                if stream_last_sig.as_ref() == Some(&sig) {
                                    stream_repeats += 1;
                                } else {
                                    stream_repeats = 0;
                                    stream_last_sig = Some(sig);
                                }
                                let lc = {
                                    let entry = stream_loop_counts
                                        .entry(tool_call_signature(&call.name, &call.arguments))
                                        .or_insert(0);
                                    *entry += 1;
                                    *entry
                                };
                                let def = defs.iter().find(|d| d.name == call.name);
                                if lc < LOOP_GUARD_NUDGE_AT
                                    && let Some(d) = def
                                    && !d.mutates
                                    && !d.requires_approval
                                    && !matches!(
                                        call.name.as_str(),
                                        "memory.page_in" | "memory.page_out"
                                    )
                                {
                                    let hv = self.hooks.pre_tool_use(
                                        &call,
                                        Some(&d.name),
                                        &ctx.session_id,
                                    );
                                    let gd = self.cfg.guardrails.decide_with_args(
                                        d,
                                        Some(&call.arguments),
                                        step,
                                        stream_repeats,
                                    );
                                    let ta = self
                                        .cfg
                                        .guardrails
                                        .trifecta_action(&stream_provenance, &call.name);
                                    if hv == HookVerdict::Allow
                                        && gd == GuardrailDecision::Allow
                                        && matches!(ta, crate::guardrails::TrifectaAction::Allow)
                                    {
                                        stream_provenance.note_tool_result(
                                            &call.name,
                                            Some(&call.arguments),
                                            &ctx.cwd,
                                        );
                                        let tools_arc = Arc::clone(&self.tools);
                                        let obs = self.observer.clone();
                                        let ctx_owned = ctx.clone();
                                        let call_owned = call.clone();
                                        let cancel_owned = cancel.clone();
                                        spawned = Some(tokio::spawn(async move {
                                            dispatch_tool_speculative(
                                                tools_arc,
                                                obs,
                                                ctx_owned,
                                                call_owned,
                                                cancel_owned,
                                            )
                                            .await
                                        }));
                                        speculative_in_flight += 1;
                                    } else {
                                        speculative_open = false;
                                    }
                                    cached_hook = Some(hv);
                                } else {
                                    speculative_open = false;
                                }
                            } else {
                                speculative_open = false;
                            }
                            speculative_handles.push(spawned);
                            pre_hook_verdicts.push(cached_hook);
                            calls.push(call);
                        }
                        ProviderEvent::CacheUsage {
                            cache_read_input_tokens,
                            cache_creation_input_tokens,
                        } => {
                            // Creation count already folded into `usage` by
                            // `usage.observe` above; read + creation also
                            // ride the step facts for the trace recorder.
                            step_cache_read_tokens = cache_read_input_tokens;
                            step_cache_creation_tokens = cache_creation_input_tokens;
                        }
                        ProviderEvent::Done {
                            finish_reason: fr,
                            prompt_tokens,
                            completion_tokens,
                        } => {
                            // First Done terminates the step: canonicalise
                            // the wire wording here too (defense in depth
                            // for providers that bypass the wire mapping)
                            // and stop consuming — anything after Done is
                            // not part of this model step. A stream that
                            // ends WITHOUT Done leaves `saw_done` false
                            // and is never a clean finish (see below).
                            saw_done = true;
                            finish_reason = canonical_finish_reason(&fr);
                            step_input_tokens = prompt_tokens;
                            step_output_tokens = completion_tokens;
                            break;
                        }
                    }
                }
                if retry_this_stream {
                    continue;
                }
                if cancel.is_cancelled() {
                    cancelled_mid_stream = true;
                }
                break (
                    turn_text,
                    calls,
                    thought_signatures,
                    finish_reason,
                    saw_done,
                    step_input_tokens,
                    step_output_tokens,
                    step_cache_read_tokens,
                    step_cache_creation_tokens,
                    cancelled_mid_stream,
                    speculative_handles,
                    pre_hook_verdicts,
                );
            };
            let mut speculative_handles = speculative_handles;
            let mut pre_hook_verdicts = pre_hook_verdicts;
            // The model stream touched the provider just now: the
            // keepalive clock restarts here, so only the following
            // tool execution (plus overhead) counts toward the TTL.
            last_provider_touch = std::time::Instant::now();

            // Model call finished: hand over to hooks before any tool runs.
            self.hooks
                .post_model_call(step, turn_text.len(), calls.len(), &finish_reason);
            // Additive trace emission (Phase 1.2): one facts event per
            // dispatched main-loop step, before any tool of this step
            // runs (tool facts follow via `dispatch_observed`).
            if let Some(observer) = &self.observer {
                observer.on_model_step_finished(&ModelStepFacts {
                    step,
                    input_tokens: step_input_tokens,
                    output_tokens: step_output_tokens,
                    cache_read_tokens: step_cache_read_tokens,
                    cache_creation_tokens: step_cache_creation_tokens,
                    finish_reason: finish_reason.clone(),
                    latency_ms: u64::try_from(model_call_started.elapsed().as_millis())
                        .unwrap_or(u64::MAX),
                    config_hash: turn_config_hash.clone(),
                });
            }

            let mut assistant_parts: Vec<ContentPart> = Vec::new();
            if !turn_text.is_empty() {
                assistant_parts.push(ContentPart::Text {
                    text: turn_text.clone(),
                });
            }
            for c in &calls {
                assistant_parts.push(ContentPart::ToolCall {
                    id: c.id.clone(),
                    name: c.name.clone(),
                    arguments: c.arguments.clone(),
                });
            }
            for (signature, tool_call_id) in thought_signatures {
                assistant_parts.push(ContentPart::ThoughtSignature {
                    signature,
                    tool_call_id,
                });
            }
            if !assistant_parts.is_empty() {
                history.push(Message {
                    role: Role::Assistant,
                    content: assistant_parts,
                });
            }
            all_text.push_str(&turn_text);

            if cancelled_mid_stream {
                for h in speculative_handles.into_iter().flatten() {
                    h.abort();
                }
                // Close any tool calls already received with an error
                // result so a resumed history has no dangling calls.
                for call in &calls {
                    history.push(Message {
                        role: Role::Tool,
                        content: vec![ContentPart::ToolResult {
                            tool_call_id: call.id.clone(),
                            name: call.name.clone(),
                            content: serde_json::json!({
                                "error": format!("tool {} cancelled", call.name)
                            }),
                            is_error: true,
                        }],
                    });
                }
                self.notify_sink(history, ctx, step)?;
                return Ok(TurnOutcome {
                    text: all_text,
                    tools_run,
                    steps: step,
                    finished_cleanly: false,
                    usage: usage.usage(),
                    cancelled: true,
                    self_refine_rounds: 0,
                    quiet_stop: false,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                });
            }

            if calls.is_empty() {
                // Clean ONLY on a canonical terminal stop that was
                // actually signalled: a missing Done (stream EOF /
                // dropped connection) is not clean, and neither are
                // truncation reasons or a bare `tool_calls` finish
                // without calls. Providers canonicalise wire wording
                // (`end_turn`/`STOP`/`completed`/… -> `stop`); the
                // agent canonicalises again on receipt (see Done arm).
                let model_stopped_cleanly = saw_done && finish_reason == "stop";
                // Self-Refine (Hermes FEEDBACK→REFINE): the same model
                // reviews its own answer and either declares it final
                // (stop marker in the feedback) or refines it. Each
                // round appends feedback + refined answer to the
                // history so the transcript stays honest and resumable.
                // Only clean finishes refine; tool turns never do.
                let mut refined_text = turn_text.clone();
                let mut refine_rounds = 0usize;
                let refine_budget = self.cfg.self_refine_rounds.min(MAX_SELF_REFINE_ROUNDS);
                if model_stopped_cleanly && refine_budget > 0 && !cancel.is_cancelled() {
                    for round in 1..=refine_budget {
                        if cancel.is_cancelled() {
                            break;
                        }
                        let feedback_prompt = format!(
                            "Review your previous answer for correctness, clarity and \
                             completeness. Reply with concise feedback only. If the answer \
                             is final, end with exactly: {SELF_REFINE_STOP_MARKER}."
                        );
                        history.push(Message::user(feedback_prompt));
                        let feedback = match self.collect_model_text(history, ctx, &cancel).await {
                            Ok(Some(text)) => text,
                            Ok(None) => break, // cancelled mid-feedback
                            Err(e) => return Err(e),
                        };
                        let continue_ = self_refine_continues(&feedback);
                        if let Some(observer) = &self.observer {
                            observer.on_self_refine_feedback(round, &feedback, continue_);
                        }
                        history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text { text: feedback }],
                        });
                        if !continue_ {
                            break;
                        }
                        history.push(Message::user(
                            "Refine your previous answer using that feedback. Reply with \
                             the improved answer only.",
                        ));
                        let refined = match self.collect_model_text(history, ctx, &cancel).await {
                            Ok(Some(text)) => text,
                            Ok(None) => break,
                            Err(e) => return Err(e),
                        };
                        history.push(Message {
                            role: Role::Assistant,
                            content: vec![ContentPart::Text {
                                text: refined.clone(),
                            }],
                        });
                        refined_text = refined;
                        refine_rounds = round;
                    }
                }
                let steps = step + 1;
                // Quiet-stop gate (Finish-Gate light): evaluated on
                // the EFFECTIVE text (a refined answer rescues the
                // turn; an empty refined text stays quiet) and the
                // tools actually executed. A quiet stop is not a
                // clean finish: reflect/ExpeL below receive
                // `finished_cleanly = false` (failure pool), the
                // sink is notified as for every finished turn, and
                // observers get the dedicated event. NOTE:
                // `SessionSink` itself lives in `sink.rs` (outside
                // this change's file scope) — the quiet_stop fact
                // rides on the outcome + observer, the sink call
                // itself stays the existing per-turn event.
                let effective_text = if refine_rounds > 0 {
                    refined_text.clone()
                } else {
                    all_text.clone()
                };
                let quiet_stop = is_quiet_stop(&effective_text, &tools_run, cancel.is_cancelled());
                // A cancel that fired during Self-Refine (the refine
                // loop above breaks out with `cancel` set) is never a
                // success: `finished_cleanly` stays false and the
                // cancelled flag is passed to reflection honestly, so
                // no success is pooled and nothing is learned from a
                // turn the user aborted mid-refine.
                let finished_cleanly =
                    model_stopped_cleanly && !quiet_stop && !cancel.is_cancelled();
                if quiet_stop && let Some(observer) = &self.observer {
                    observer.on_quiet_stop();
                }
                self.notify_sink(history, ctx, steps)?;
                self.reflect_after_turn(
                    history,
                    ctx,
                    crate::reflect::TurnSignal {
                        finished_cleanly,
                        cancelled: cancel.is_cancelled(),
                        steps_exhausted: false,
                        tool_errors: turn_tool_error,
                        tools_executed: tools_run.len(),
                        loop_guard_stopped: false,
                        quiet_stop,
                        explicit_outcome: self.cfg.explicit_outcome_signal,
                        user_correction,
                        steps,
                        loop_guard_nudged,
                        recovered_tool_error,
                        task_p50_steps: None,
                    },
                    &injected_memory_ids,
                    &active_playbook_ids,
                    &lesson_state.rendered,
                    &lesson_call_log,
                )
                .await;
                return Ok(TurnOutcome {
                    text: effective_text,
                    tools_run,
                    steps,
                    finished_cleanly,
                    usage: usage.usage(),
                    cancelled: cancel.is_cancelled(),
                    self_refine_rounds: refine_rounds,
                    quiet_stop,
                    loop_guard_stopped: false,
                    stall_aborted: false,
                    stall_would_nudge,
                    stall_would_abort,
                });
            }

            // Local definitions (`defs`) were built before `req` above so both
            // `stream.next()` pre-dispatch and Phase 1 guardrails share them.

            // --- Parallel read-only dispatch (Masterplan 1.5) ---
            //
            // Phase 1 evaluates every synchronous per-call gate of
            // this batch in ORIGINAL order — cancel check, malformed
            // arguments, loop-guard counting (nudge/abort), guardrail
            // decision, PreToolUse hook, lethal-trifecta gate — and
            // classifies each call `Prepared`. Phase 2 then walks the
            // batch in original order executing: Immediate results are
            // already determined (never dispatched, never counted
            // executed); consecutive Parallel calls (definition
            // `!mutates && !requires_approval`, composed decision
            // Allow, not the agent-local paging tools) dispatch
            // concurrently in bounded chunks via `dispatch_observed`
            // (for `!mutates` that IS `dispatch_with_ledger`: no
            // checkpoint snapshot, no effect-ledger row, executed);
            // everything else keeps the exact serial path (snapshot,
            // ledger, approval ask) in batch order. Results, hooks,
            // provenance and `tools_run` accounting are applied in
            // Phase 2 batch order, so completion order can never
            // leak into history. Loop-guard counts are taken in
            // Phase 1 in batch order — identical calls count exactly
            // as in the old serial loop.
            //
            // Trifecta subtlety: Phase-1 decisions precede every
            // result of this batch, while the serial loop decided
            // call i AFTER call i-1's result had poisoned provenance.
            // `note_tool_result` is a pure name+args function, so a
            // tentative provenance clone seeded with the note of
            // every may-dispatch call (Allow or NeedsApproval)
            // reproduces the serial decisions; for approval-/
            // ledger-gated calls that then never dispatch it can
            // only over-approximate (trifecta intervenes earlier) —
            // the fail-safe direction, never a loosened gate.
            enum Prepared {
                /// Result already determined in Phase 1; never
                /// dispatched. `run_post` keeps the old split:
                /// denied/blocked outputs were post-processed
                /// (PostToolUse + provenance + error marks), the
                /// malformed/nudged continue-paths were not.
                Immediate {
                    call_idx: usize,
                    content: serde_json::Value,
                    is_error: bool,
                    run_post: bool,
                    mark_recovered: bool,
                    nudged: bool,
                    loop_count: usize,
                    paths_len: usize,
                },
                /// Read-only, decision Allow: may run concurrently
                /// with neighbouring Parallel calls.
                Parallel { call_idx: usize, paths_len: usize },
                /// Mutating / approval-gated / paging: exact old
                /// serial path (snapshot → approval → ledger →
                /// dispatch) in Phase 2 batch order.
                Serial {
                    call_idx: usize,
                    decision: GuardrailDecision,
                    mutates: bool,
                    paths_len: usize,
                },
                /// Loop-guard abort at this call: Phase 2 closes
                /// this and every remaining call with the abort text.
                Abort { call_idx: usize, count: usize },
                /// Cancel observed in Phase 1 at this call: Phase 2
                /// closes this and every remaining call cancelled.
                CancelFrom { call_idx: usize },
            }
            let prepared_call_idx = |item: &Prepared| match item {
                Prepared::Immediate { call_idx, .. }
                | Prepared::Parallel { call_idx, .. }
                | Prepared::Serial { call_idx, .. }
                | Prepared::Abort { call_idx, .. }
                | Prepared::CancelFrom { call_idx } => *call_idx,
            };

            // Stall detection: this batch's results feed the tracker
            // (via `finish_tool_result` in Phase 2) and are judged
            // once, at step end, after the loop guard had its say.
            stall_tracker.begin_step();
            // Phase 1: serial gate evaluation in batch order.
            let mut prepared: Vec<Prepared> = Vec::with_capacity(calls.len());
            let mut tentative_provenance = provenance;
            for (call_idx, call) in calls.iter().enumerate() {
                // State-retrieval query input: paths this turn's tool
                // arguments have touched so far (on-error point (b)
                // signature; collected before any error branch can fire).
                paths_from_json_value(&call.arguments, &ctx.cwd, &mut turn_touched_paths);
                if cancel.is_cancelled() {
                    prepared.push(Prepared::CancelFrom { call_idx });
                    break;
                }
                // Malformed tool JSON is NEVER dispatched: providers
                // mark truncated/corrupt argument strings (see
                // `parse_tool_arguments`) and a literal null is treated
                // the same way. The model gets an honest tool-error
                // result naming the raw fragment; the call does not
                // count as executed (`tools_run`) and does not feed
                // the loop guard.
                if let Some(raw_detail) = malformed_arguments_detail(&call.arguments) {
                    let shown: String = raw_detail.chars().take(200).collect();
                    let text = if shown.is_empty() {
                        format!(
                            "tool {} not dispatched: arguments missing or null \
                             (truncated tool JSON)",
                            call.name
                        )
                    } else {
                        format!(
                            "tool {} not dispatched: malformed JSON arguments \
                             (truncated/corrupt): {shown}",
                            call.name
                        )
                    };
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: serde_json::json!({ "error": text }),
                        is_error: true,
                        run_post: false,
                        mark_recovered: true,
                        nudged: false,
                        loop_count: 0,
                        paths_len: turn_touched_paths.len(),
                    });
                    continue;
                }
                paths_from_json_value(&call.arguments, &ctx.cwd, &mut turn_touched_paths);
                let paths_len = turn_touched_paths.len();
                let sig = (call.name.clone(), call.arguments.to_string());
                if last_call_sig.as_ref() == Some(&sig) {
                    repeats += 1;
                } else {
                    repeats = 0;
                    last_call_sig = Some(sig);
                }
                // Loop guard: count this (name, canonical-arguments
                // hash) across the WHOLE turn (interleaved repeats
                // count too, unlike the consecutive `repeats` above
                // which still feeds the security guardrails). From
                // the 3rd identical call the call is NOT dispatched:
                // the model gets a deterministic nudge as tool result
                // and can change approach. At the 5th identical call
                // the turn aborts honestly (`loop_guard_stopped`).
                // Nudged/aborted calls are not added to `tools_run`
                // (that list holds calls actually executed).
                let sig = tool_call_signature(&call.name, &call.arguments);
                // Interactive live-browser tools observe mutable web state: executing a
                // *different* browser action (e.g. clicking the next quiz answer) changes the
                // page, so reset prior browser loop counts for other signatures while still
                // catching genuine back-to-back stuck repetitions.
                let is_browser = call.name.starts_with("browser.");
                if is_browser {
                    loop_counts.retain(|k, _| !k.0.starts_with("browser.") || *k == sig);
                }
                let loop_count = {
                    let entry = loop_counts.entry(sig).or_insert(0);
                    *entry += 1;
                    *entry
                };
                // Interactive browser flows legitimately repeat identical clicks across consecutive
                // pages (e.g. clicking "Next" / flipping cards 4-5 times in a row), so allow a higher
                // consecutive threshold before nudging/aborting while still catching real infinite loops.
                let nudge_at = if is_browser {
                    LOOP_GUARD_NUDGE_AT + 3
                } else {
                    LOOP_GUARD_NUDGE_AT
                };
                let abort_at = if is_browser {
                    LOOP_GUARD_ABORT_AT + 5
                } else {
                    LOOP_GUARD_ABORT_AT
                };
                if loop_count >= abort_at {
                    prepared.push(Prepared::Abort {
                        call_idx,
                        count: loop_count,
                    });
                    break;
                }
                if loop_count >= nudge_at {
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: serde_json::json!({
                            "error": loop_guard_nudge_text(&call.name, loop_count)
                        }),
                        is_error: true,
                        run_post: false,
                        mark_recovered: false,
                        nudged: true,
                        loop_count,
                        paths_len,
                    });
                    continue;
                }
                let def = defs.iter().find(|d| d.name == call.name).cloned();
                let def_for_hook = def.as_ref().map(|d| d.name.as_str());
                // Hook verdicts compose with guardrails: a hook Block wins
                // over everything; RequireApproval forces the human path.
                // Reuse the cached verdict when pre-dispatch already ran it.
                let hook_verdict = pre_hook_verdicts
                    .get_mut(call_idx)
                    .and_then(Option::take)
                    .unwrap_or_else(|| {
                        self.hooks.pre_tool_use(call, def_for_hook, &ctx.session_id)
                    });
                let mut decision = match &def {
                    // decide_with_args (minimal guardrail-API wiring):
                    // mutating fs tools on .git/ or checkpoint paths
                    // need approval even when the definition is ungated.
                    Some(d) => self.cfg.guardrails.decide_with_args(
                        d,
                        Some(&call.arguments),
                        step,
                        repeats,
                    ),
                    None => GuardrailDecision::Deny,
                };
                // Hooks compose on top: Block always wins; RequireApproval
                // forces the human path. Approval itself goes through
                // ask_approval (async approver -> sync callback -> deny)
                // and dispatch through dispatch_observed (observer +
                // cancellation) so ACP cancel/observer semantics hold.
                let mut hook_block_reason: Option<String> = None;
                match hook_verdict {
                    HookVerdict::Block { reason } => {
                        hook_block_reason = Some(reason);
                        decision = GuardrailDecision::Deny;
                    }
                    HookVerdict::RequireApproval if decision == GuardrailDecision::Allow => {
                        decision = GuardrailDecision::NeedsApproval;
                    }
                    _ => {}
                }
                // Lethal-trifecta gate (deterministic, guardrails.rs):
                // private+untrusted mixed in this turn's context and an
                // egress tool is called => confirm (human path) or
                // block per PRIMECORTEX_TRIFECTA. Budget/hook denies
                // above already won; nothing here can loosen them.
                // Evaluated against the tentative provenance (see the
                // Phase-1 note above) so an earlier same-batch
                // untrusted result already counts, exactly as the
                // serial loop saw it.
                let mut trifecta_block_reason: Option<String> = None;
                if decision != GuardrailDecision::Deny {
                    match self
                        .cfg
                        .guardrails
                        .trifecta_action(&tentative_provenance, &call.name)
                    {
                        crate::guardrails::TrifectaAction::Allow => {}
                        crate::guardrails::TrifectaAction::Confirm
                            if decision == GuardrailDecision::Allow =>
                        {
                            decision = GuardrailDecision::NeedsApproval;
                        }
                        crate::guardrails::TrifectaAction::Block(reason) => {
                            trifecta_block_reason = Some(reason);
                            decision = GuardrailDecision::Deny;
                        }
                        crate::guardrails::TrifectaAction::Confirm => {}
                    }
                }
                // Tentative provenance note for LATER calls of this
                // batch (name+args only — see Phase-1 note above).
                if decision != GuardrailDecision::Deny {
                    tentative_provenance.note_tool_result(
                        &call.name,
                        Some(&call.arguments),
                        &ctx.cwd,
                    );
                }
                if let Some(reason) = &hook_block_reason {
                    prepared.push(Prepared::Immediate {
                        call_idx,
                        content: primecortex_types::ToolOutput::error(format!(
                            "tool {} blocked by hook: {reason}",
                            call.name
                        ))
                        .content,
                        is_error: true,
                        run_post: true,
                        mark_recovered: true,
                        nudged: false,
                        loop_count: 0,
                        paths_len,
                    });
                    continue;
                }
                match decision {
                    GuardrailDecision::Deny => {
                        prepared.push(Prepared::Immediate {
                            call_idx,
                            content: primecortex_types::ToolOutput::error(
                                match &trifecta_block_reason {
                                    Some(reason) => format!(
                                        "tool {} blocked by lethal-trifecta policy: {reason}",
                                        call.name
                                    ),
                                    None => format!(
                                        "tool {} denied by guardrails (step budget or repeat limit)",
                                        call.name
                                    ),
                                },
                            )
                            .content,
                            is_error: true,
                            run_post: true,
                            mark_recovered: true,
                            nudged: false,
                            loop_count: 0,
                            paths_len,
                        });
                    }
                    // Parallel-eligible: read-only by definition
                    // (`!mutates && !requires_approval`), composed
                    // decision Allow (no hook/trifecta approval or
                    // block), and not an agent-local paging tool
                    // (those mutate paged_state under a lock — the
                    // lock serialises them anyway, and their order
                    // vs. page rendering must stay exact).
                    GuardrailDecision::Allow
                        if def
                            .as_ref()
                            .is_some_and(|d| !d.mutates && !d.requires_approval)
                            && !matches!(
                                call.name.as_str(),
                                "memory.page_in" | "memory.page_out"
                            ) =>
                    {
                        prepared.push(Prepared::Parallel {
                            call_idx,
                            paths_len,
                        });
                    }
                    other => {
                        prepared.push(Prepared::Serial {
                            call_idx,
                            decision: other,
                            mutates: def.as_ref().is_some_and(|d| d.mutates),
                            paths_len,
                        });
                    }
                }
            }

            // Phase 2: execute in ORIGINAL batch order. Parallel runs
            // overlap only their tool executions; every result,
            // hook, provenance note and `tools_run` entry lands in
            // batch order, so the transcript is identical to the
            // serial loop's (modulo wall-clock).
            let mut pidx = 0usize;
            while pidx < prepared.len() {
                let idx = pidx;
                // Cancel between items (e.g. fired by a synchronous
                // hook): close every not-yet-resulted call honestly,
                // as the old loop-top cancel check did. Immediate
                // items are exempt: Phase 1 already applied the
                // cancel-before-malformed order for them, and their
                // processing is synchronous (no await to race).
                if cancel.is_cancelled() && !matches!(prepared[idx], Prepared::Immediate { .. }) {
                    let from = prepared_call_idx(&prepared[idx]);
                    for remaining in &calls[from..] {
                        history.push(Message {
                            role: Role::Tool,
                            content: vec![ContentPart::ToolResult {
                                tool_call_id: remaining.id.clone(),
                                name: remaining.name.clone(),
                                content: serde_json::json!({
                                    "error": format!("tool {} cancelled", remaining.name)
                                }),
                                is_error: true,
                            }],
                        });
                    }
                    self.notify_sink(history, ctx, step)?;
                    return Ok(TurnOutcome {
                        text: all_text,
                        tools_run,
                        steps: step,
                        finished_cleanly: false,
                        usage: usage.usage(),
                        cancelled: true,
                        self_refine_rounds: 0,
                        quiet_stop: false,
                        loop_guard_stopped: false,
                        stall_aborted: false,
                        stall_would_nudge,
                        stall_would_abort,
                    });
                }
                match &prepared[idx] {
                    Prepared::Immediate {
                        call_idx,
                        content,
                        is_error,
                        run_post,
                        mark_recovered,
                        nudged,
                        loop_count,
                        paths_len,
                    } => {
                        let call = &calls[*call_idx];
                        if *nudged && let Some(observer) = &self.observer {
                            observer.on_loop_guard(&call.name, *loop_count);
                        }
                        // Immediate calls never executed (tracker:
                        // errors still feed the stall streak); the
                        // mutates flag only matters for executed calls.
                        let call_mutates = defs
                            .iter()
                            .find(|d| d.name == call.name)
                            .is_some_and(|d| d.mutates);
                        self.finish_tool_result(
                            ctx,
                            call,
                            content.clone(),
                            *is_error,
                            false,
                            false,
                            *run_post,
                            *mark_recovered,
                            *nudged,
                            history,
                            &mut tools_run,
                            &mut turn_tool_error,
                            &mut recovered_tool_error,
                            &mut loop_guard_nudged,
                            &mut state_on_error_done,
                            &turn_touched_paths[..*paths_len],
                            &mut dynamic_context,
                            &mut injected_memory_ids,
                            &mut provenance,
                            call_mutates,
                            std::time::Duration::ZERO,
                            &mut stall_tracker,
                            &mut lesson_state,
                            &mut injection_plan,
                            &mut lesson_call_log,
                        );
                        if dynamic_context.len() > sent_annex_offset
                            && let Some(tool_msg_idx) = history.len().checked_sub(1)
                        {
                            mid_turn_annexes.push((
                                tool_msg_idx,
                                dynamic_context[sent_annex_offset..].to_owned(),
                            ));
                            sent_annex_offset = dynamic_context.len();
                        }
                        pidx += 1;
                    }
                    Prepared::Parallel { .. } => {
                        let mut run_end = idx + 1;
                        while run_end < prepared.len()
                            && matches!(prepared[run_end], Prepared::Parallel { .. })
                        {
                            run_end += 1;
                        }
                        let run = &prepared[idx..run_end];
                        // Bounded-parallel dispatch: reuse speculative handles
                        // spawned during `stream.next()` or launch `dispatch_observed`
                        // in chunks of at most MAX_PARALLEL_TOOL_CONCURRENCY.
                        let mut outputs: Vec<(
                            primecortex_types::ToolOutput,
                            bool,
                            std::time::Duration,
                        )> = Vec::with_capacity(run.len());
                        for chunk in run.chunks(MAX_PARALLEL_TOOL_CONCURRENCY) {
                            if cancel.is_cancelled() && !outputs.is_empty() {
                                for item in chunk {
                                    let cidx = prepared_call_idx(item);
                                    if let Some(h) =
                                        speculative_handles.get_mut(cidx).and_then(Option::take)
                                    {
                                        h.abort();
                                    }
                                    let name = calls[cidx].name.clone();
                                    outputs.push((
                                        primecortex_types::ToolOutput::error(format!(
                                            "tool {name} cancelled"
                                        )),
                                        false,
                                        std::time::Duration::ZERO,
                                    ));
                                }
                                continue;
                            }
                            let chunk_items: Vec<(usize, Option<SpeculativeHandle>)> = chunk
                                .iter()
                                .map(|item| {
                                    let cidx = prepared_call_idx(item);
                                    let handle =
                                        speculative_handles.get_mut(cidx).and_then(Option::take);
                                    (cidx, handle)
                                })
                                .collect();
                            let futs = chunk_items.into_iter().map(|(cidx, spec_handle)| {
                                let call_ref = &calls[cidx];
                                let cancel_cloned = cancel.clone();
                                async move {
                                    if let Some(handle) = spec_handle {
                                        match handle.await {
                                            Ok(res) => res,
                                            Err(_) => {
                                                self.dispatch_observed(
                                                    ctx,
                                                    call_ref,
                                                    &cancel_cloned,
                                                )
                                                .await
                                            }
                                        }
                                    } else {
                                        self.dispatch_observed(ctx, call_ref, &cancel_cloned).await
                                    }
                                }
                            });
                            for (output, latency) in futures::future::join_all(futs).await {
                                outputs.push((output, true, latency));
                            }
                        }
                        if cancel.is_cancelled() {
                            // Mid-run cancel: every dispatched call
                            // gets its (cancelled) result, later calls
                            // were never dispatched and get the same
                            // cancelled close; remaining batch calls
                            // are closed cancelled too. No result
                            // corpses, tools_run counts only entered
                            // dispatches.
                            for (item, (output, executed, _)) in run.iter().zip(outputs.iter()) {
                                let call = &calls[prepared_call_idx(item)];
                                if *executed {
                                    tools_run.push(call.name.clone());
                                }
                                history.push(Message {
                                    role: Role::Tool,
                                    content: vec![ContentPart::ToolResult {
                                        tool_call_id: call.id.clone(),
                                        name: call.name.clone(),
                                        content: output.content.clone(),
                                        is_error: output.is_error,
                                    }],
                                });
                            }
                            let from = prepared_call_idx(run.last().expect("run non-empty")) + 1;
                            for remaining in &calls[from..] {
                                history.push(Message {
                                    role: Role::Tool,
                                    content: vec![ContentPart::ToolResult {
                                        tool_call_id: remaining.id.clone(),
                                        name: remaining.name.clone(),
                                        content: serde_json::json!({
                                            "error": format!("tool {} cancelled", remaining.name)
                                        }),
                                        is_error: true,
                                    }],
                                });
                            }
                            self.notify_sink(history, ctx, step)?;
                            return Ok(TurnOutcome {
                                text: all_text,
                                tools_run,
                                steps: step,
                                finished_cleanly: false,
                                usage: usage.usage(),
                                cancelled: true,
                                self_refine_rounds: 0,
                                quiet_stop: false,
                                loop_guard_stopped: false,
                                stall_aborted: false,
                                stall_would_nudge,
                                stall_would_abort,
                            });
                        }
                        for (item, (output, executed, tool_latency)) in run.iter().zip(outputs) {
                            let (call_idx, paths_len) = match item {
                                Prepared::Parallel {
                                    call_idx,
                                    paths_len,
                                } => (*call_idx, *paths_len),
                                _ => unreachable!("run contains only Parallel items"),
                            };
                            let call = &calls[call_idx];
                            self.finish_tool_result(
                                ctx,
                                call,
                                output.content,
                                output.is_error,
                                executed,
                                true,
                                true,
                                true,
                                false,
                                history,
                                &mut tools_run,
                                &mut turn_tool_error,
                                &mut recovered_tool_error,
                                &mut loop_guard_nudged,
                                &mut state_on_error_done,
                                &turn_touched_paths[..paths_len],
                                &mut dynamic_context,
                                &mut injected_memory_ids,
                                &mut provenance,
                                false,
                                tool_latency,
                                &mut stall_tracker,
                                &mut lesson_state,
                                &mut injection_plan,
                                &mut lesson_call_log,
                            );
                            if dynamic_context.len() > sent_annex_offset
                                && let Some(tool_msg_idx) = history.len().checked_sub(1)
                            {
                                mid_turn_annexes.push((
                                    tool_msg_idx,
                                    dynamic_context[sent_annex_offset..].to_owned(),
                                ));
                                sent_annex_offset = dynamic_context.len();
                            }
                        }
                        pidx = run_end;
                    }
                    Prepared::Serial {
                        call_idx,
                        decision,
                        mutates,
                        paths_len,
                    } => {
                        let call_idx = *call_idx;
                        let paths_len = *paths_len;
                        let call = &calls[call_idx];
                        // `executed` = the registry/page dispatch function was
                        // actually entered (ledger-blocked, denied, blocked,
                        // unapproved and nudged calls are NOT executed and
                        // must not land in `tools_run` / quiet-stop logic).
                        let mut dispatched = false;
                        let mut executed = false;
                        let mut tool_latency = std::time::Duration::ZERO;
                        let output = match decision {
                            GuardrailDecision::Allow => {
                                self.snapshot_before_dispatch(ctx, call, *mutates);
                                let (out, ran, latency) = self
                                    .dispatch_with_ledger(
                                        ctx,
                                        call,
                                        &cancel,
                                        *mutates,
                                        ledger_turn_index,
                                        &mut ledger_call_index,
                                    )
                                    .await;
                                dispatched = ran;
                                executed = ran;
                                tool_latency = latency;
                                out
                            }
                            GuardrailDecision::NeedsApproval => {
                                let approved = self.ask_approval(ctx, call, &cancel).await;
                                if cancel.is_cancelled() {
                                    history.push(Message {
                                        role: Role::Tool,
                                        content: vec![ContentPart::ToolResult {
                                            tool_call_id: call.id.clone(),
                                            name: call.name.clone(),
                                            content: serde_json::json!({
                                                "error": format!("tool {} cancelled", call.name)
                                            }),
                                            is_error: true,
                                        }],
                                    });
                                    self.notify_sink(history, ctx, step)?;
                                    return Ok(TurnOutcome {
                                        text: all_text,
                                        tools_run,
                                        steps: step,
                                        finished_cleanly: false,
                                        usage: usage.usage(),
                                        cancelled: true,
                                        self_refine_rounds: 0,
                                        quiet_stop: false,
                                        loop_guard_stopped: false,
                                        stall_aborted: false,
                                        stall_would_nudge,
                                        stall_would_abort,
                                    });
                                }
                                if approved {
                                    self.snapshot_before_dispatch(ctx, call, *mutates);
                                    let (out, ran, latency) = self
                                        .dispatch_with_ledger(
                                            ctx,
                                            call,
                                            &cancel,
                                            *mutates,
                                            ledger_turn_index,
                                            &mut ledger_call_index,
                                        )
                                        .await;
                                    dispatched = ran;
                                    executed = ran;
                                    tool_latency = latency;
                                    out
                                } else {
                                    primecortex_types::ToolOutput::error(format!(
                                        "tool {} was not approved by the user",
                                        call.name
                                    ))
                                }
                            }
                            // Unreachable by construction (Deny is
                            // classified Immediate in Phase 1); kept
                            // as the old denied output, never executed.
                            GuardrailDecision::Deny => {
                                primecortex_types::ToolOutput::error(format!(
                                    "tool {} denied by guardrails (step budget or repeat limit)",
                                    call.name
                                ))
                            }
                        };
                        if cancel.is_cancelled() {
                            // Dispatch was cut short mid-tool: the output above is
                            // the synthetic cancelled error from dispatch_observed
                            // (or an approval race); record it and stop the turn.
                            // Only a call whose dispatch was actually entered
                            // counts as executed.
                            if executed {
                                tools_run.push(call.name.clone());
                            }
                            history.push(Message {
                                role: Role::Tool,
                                content: vec![ContentPart::ToolResult {
                                    tool_call_id: call.id.clone(),
                                    name: call.name.clone(),
                                    content: output.content,
                                    is_error: output.is_error,
                                }],
                            });
                            // Remaining batch calls never ran.
                            for remaining in &calls[call_idx + 1..] {
                                history.push(Message {
                                    role: Role::Tool,
                                    content: vec![ContentPart::ToolResult {
                                        tool_call_id: remaining.id.clone(),
                                        name: remaining.name.clone(),
                                        content: serde_json::json!({
                                            "error": format!("tool {} cancelled", remaining.name)
                                        }),
                                        is_error: true,
                                    }],
                                });
                            }
                            self.notify_sink(history, ctx, step)?;
                            return Ok(TurnOutcome {
                                text: all_text,
                                tools_run,
                                steps: step,
                                finished_cleanly: false,
                                usage: usage.usage(),
                                cancelled: true,
                                self_refine_rounds: 0,
                                quiet_stop: false,
                                loop_guard_stopped: false,
                                stall_aborted: false,
                                stall_would_nudge,
                                stall_would_abort,
                            });
                        }
                        self.finish_tool_result(
                            ctx,
                            call,
                            output.content,
                            output.is_error,
                            executed,
                            dispatched,
                            true,
                            true,
                            false,
                            history,
                            &mut tools_run,
                            &mut turn_tool_error,
                            &mut recovered_tool_error,
                            &mut loop_guard_nudged,
                            &mut state_on_error_done,
                            &turn_touched_paths[..paths_len],
                            &mut dynamic_context,
                            &mut injected_memory_ids,
                            &mut provenance,
                            *mutates,
                            tool_latency,
                            &mut stall_tracker,
                            &mut lesson_state,
                            &mut injection_plan,
                            &mut lesson_call_log,
                        );
                        if dynamic_context.len() > sent_annex_offset
                            && let Some(tool_msg_idx) = history.len().checked_sub(1)
                        {
                            mid_turn_annexes.push((
                                tool_msg_idx,
                                dynamic_context[sent_annex_offset..].to_owned(),
                            ));
                            sent_annex_offset = dynamic_context.len();
                        }
                        pidx += 1;
                    }
                    Prepared::Abort { call_idx, count } => {
                        for h in speculative_handles.into_iter().flatten() {
                            h.abort();
                        }
                        let call = &calls[*call_idx];
                        if let Some(observer) = &self.observer {
                            observer.on_loop_guard(&call.name, *count);
                        }
                        let abort_text = loop_guard_abort_text(&call.name, *count);
                        for remaining in &calls[*call_idx..] {
                            history.push(Message {
                                role: Role::Tool,
                                content: vec![ContentPart::ToolResult {
                                    tool_call_id: remaining.id.clone(),
                                    name: remaining.name.clone(),
                                    content: serde_json::json!({ "error": abort_text.clone() }),
                                    is_error: true,
                                }],
                            });
                        }
                        if !all_text.is_empty() && !all_text.ends_with('\n') {
                            all_text.push('\n');
                        }
                        all_text.push_str(&abort_text);
                        self.notify_sink(history, ctx, step + 1)?;
                        self.reflect_after_turn(
                            history,
                            ctx,
                            crate::reflect::TurnSignal {
                                finished_cleanly: false,
                                cancelled: false,
                                steps_exhausted: false,
                                tool_errors: true,
                                tools_executed: tools_run.len(),
                                loop_guard_stopped: true,
                                quiet_stop: false,
                                explicit_outcome: self.cfg.explicit_outcome_signal,
                                user_correction,
                                steps: step + 1,
                                loop_guard_nudged,
                                recovered_tool_error,
                                task_p50_steps: None,
                            },
                            &injected_memory_ids,
                            &active_playbook_ids,
                            &lesson_state.rendered,
                            &lesson_call_log,
                        )
                        .await;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step + 1,
                            finished_cleanly: false,
                            usage: usage.usage(),
                            cancelled: false,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: true,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                        });
                    }
                    Prepared::CancelFrom { call_idx } => {
                        // Phase 1 observed the cancel here. Items
                        // before it were already processed above in
                        // order; close this call and the rest.
                        // (The loop-top cancel check normally fires
                        // first; this arm keeps the classification
                        // total.)
                        for remaining in &calls[*call_idx..] {
                            history.push(Message {
                                role: Role::Tool,
                                content: vec![ContentPart::ToolResult {
                                    tool_call_id: remaining.id.clone(),
                                    name: remaining.name.clone(),
                                    content: serde_json::json!({
                                        "error": format!("tool {} cancelled", remaining.name)
                                    }),
                                    is_error: true,
                                }],
                            });
                        }
                        self.notify_sink(history, ctx, step)?;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step,
                            finished_cleanly: false,
                            usage: usage.usage(),
                            cancelled: true,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: false,
                            stall_would_nudge,
                            stall_would_abort,
                        });
                    }
                }
            }
            // Stall detection (Masterplan 2.6): judge this step's
            // progress AFTER the unchanged identical-call loop guard
            // already had its say in Phase 1. First stall = ONE
            // replan nudge appended to the step's last tool result
            // (no fake tool message, no silent spin); a second stall
            // trigger without intervening progress aborts honestly.
            // Cancel/abort paths above return before this point, so
            // cancellation semantics are untouched.
            match stall_tracker.finish_step() {
                StallVerdict::Progress | StallVerdict::Continue => {}
                StallVerdict::Nudge { reason, error } => {
                    if self.stall_shadow {
                        // Shadow (Opus Runde 3): record the
                        // would-nudge fact only — no hint text, the
                        // model never sees a nudge that proof runs
                        // must not contain.
                        stall_would_nudge = true;
                        if let Some(observer) = &self.observer {
                            observer.on_stall_shadow(reason, false);
                        }
                    } else {
                        if let Some(observer) = &self.observer {
                            observer.on_stall_detected(reason, false);
                        }
                        append_tool_result_hint(
                            history,
                            &stall_nudge_text(reason, error.as_deref()),
                        );
                    }
                }
                StallVerdict::Abort { reason, error } => {
                    if self.stall_shadow {
                        // Shadow: record the would-abort fact and
                        // let the turn run on (a verified success
                        // after this point is a measured false
                        // abort). The tracker keeps its nudged
                        // state, so further no-progress steps keep
                        // reporting would-abort facts until progress
                        // resets the episode.
                        stall_would_abort = true;
                        if let Some(observer) = &self.observer {
                            observer.on_stall_shadow(reason, true);
                        }
                    } else {
                        if let Some(observer) = &self.observer {
                            observer.on_stall_detected(reason, true);
                        }
                        let abort_text = stall_abort_text(reason, error.as_deref());
                        append_tool_result_hint(history, &abort_text);
                        if !all_text.is_empty() && !all_text.ends_with('\n') {
                            all_text.push('\n');
                        }
                        all_text.push_str(&abort_text);
                        self.notify_sink(history, ctx, step + 1)?;
                        // NOTE: `TurnSignal` (reflect.rs, outside this
                        // change's file scope) has no stall flag yet;
                        // `finished_cleanly: false` + tool errors already
                        // classify the episode as failure there, and the
                        // stall label lives on the outcome itself.
                        self.reflect_after_turn(
                            history,
                            ctx,
                            crate::reflect::TurnSignal {
                                finished_cleanly: false,
                                cancelled: false,
                                steps_exhausted: false,
                                tool_errors: true,
                                tools_executed: tools_run.len(),
                                loop_guard_stopped: false,
                                quiet_stop: false,
                                explicit_outcome: self.cfg.explicit_outcome_signal,
                                user_correction,
                                steps: step + 1,
                                loop_guard_nudged,
                                recovered_tool_error,
                                task_p50_steps: None,
                            },
                            &injected_memory_ids,
                            &active_playbook_ids,
                            &lesson_state.rendered,
                            &lesson_call_log,
                        )
                        .await;
                        return Ok(TurnOutcome {
                            text: all_text,
                            tools_run,
                            steps: step + 1,
                            finished_cleanly: false,
                            usage: usage.usage(),
                            cancelled: false,
                            self_refine_rounds: 0,
                            quiet_stop: false,
                            loop_guard_stopped: false,
                            stall_aborted: true,
                            stall_would_nudge,
                            stall_would_abort,
                        });
                    }
                }
            }
        }

        let steps = self.cfg.guardrails.max_steps;
        self.notify_sink(history, ctx, steps)?;
        if !cancel.is_cancelled() {
            self.reflect_after_turn(
                history,
                ctx,
                crate::reflect::TurnSignal {
                    finished_cleanly: false,
                    cancelled: cancel.is_cancelled(),
                    steps_exhausted: true,
                    tool_errors: turn_tool_error,
                    tools_executed: tools_run.len(),
                    loop_guard_stopped: false,
                    quiet_stop: false,
                    explicit_outcome: self.cfg.explicit_outcome_signal,
                    user_correction,
                    steps,
                    loop_guard_nudged,
                    recovered_tool_error,
                    task_p50_steps: None,
                },
                &injected_memory_ids,
                &active_playbook_ids,
                &lesson_state.rendered,
                &lesson_call_log,
            )
            .await;
        }
        Ok(TurnOutcome {
            text: all_text,
            tools_run,
            steps,
            finished_cleanly: false,
            usage: usage.usage(),
            cancelled: cancel.is_cancelled(),
            self_refine_rounds: 0,
            quiet_stop: false,
            loop_guard_stopped: false,
            stall_aborted: false,
            stall_would_nudge,
            stall_would_abort,
        })
    }
}
