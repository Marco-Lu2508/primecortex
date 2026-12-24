//! Turn setup: everything [`Agent::run_turn_cancellable_with_media`]
//! does before the step loop (context expansion, provenance seeding,
//! learned-context candidate planning and budget assembly), extracted
//! verbatim from `turn.rs` so the loop itself stays readable.

use primecortex_tools::ToolContext;
use primecortex_types::{ContentPart, Message};

use super::*;

/// Pre-loop state of one turn, built by [`Agent::prepare_turn`] and
/// consumed by the step loop in `turn.rs`.
pub(super) struct TurnSetup {
    pub(super) system: String,
    pub(super) turn_user_text: String,
    pub(super) provenance: crate::guardrails::TurnProvenance,
    pub(super) dynamic_context: String,
    pub(super) injected_memory_ids: Vec<String>,
    pub(super) active_playbook_ids: Vec<String>,
    pub(super) injection_plan: Vec<InjectionPlanRow>,
    pub(super) lesson_state: LessonTurnState,
    pub(super) lesson_call_log: Vec<String>,
    pub(super) turn_start_dynamic_len: usize,
    pub(super) sent_annex_offset: usize,
    pub(super) mid_turn_annexes: Vec<(usize, String)>,
    pub(super) all_text: String,
    pub(super) tools_run: Vec<String>,
    pub(super) user_correction: bool,
    pub(super) turn_tool_error: bool,
    pub(super) loop_guard_nudged: bool,
    pub(super) recovered_tool_error: bool,
    pub(super) state_on_error_done: bool,
    pub(super) turn_touched_paths: Vec<String>,
    pub(super) ledger_turn_index: i64,
    pub(super) ledger_call_index: i64,
    pub(super) last_call_sig: Option<(String, String)>,
    pub(super) repeats: usize,
    pub(super) loop_counts: std::collections::HashMap<(String, u64), usize>,
    /// Tools already denied headless this turn (no approver
    /// wired); a repeat of the same tool replays the headless
    /// denial text without asking again (T25 item 2).
    pub(super) headless_denied_tools: std::collections::HashSet<String>,
    pub(super) stall_tracker: StallTracker,
    pub(super) stall_would_nudge: bool,
    pub(super) stall_would_abort: bool,
    pub(super) paging_budget: Option<usize>,
    pub(super) usage: UsageAccounting,
    pub(super) last_provider_touch: std::time::Instant,
    pub(super) turn_config_hash: String,
    /// Tool definitions cached at turn start (spec T7B item 8): the
    /// registry rebuild + sort happens once per turn, not per step;
    /// the loop refreshes this only when the deferred-activation
    /// fingerprint changes mid-turn (`tool_search` activations).
    pub(super) tool_defs: Arc<Vec<primecortex_types::ToolDefinition>>,
    /// Turn-start structure identity (T32 probes + writer scope).
    pub(super) structure: crate::agent::lessons::discovered::TurnStructure,
}

impl Agent {
    /// Verification evidence of the turn slice so far (Wave 4
    /// item 10): derived from the transcript + tool-definition
    /// `mutates` bits via
    /// [`crate::reflect::derive_verification_evidence`]. Called at
    /// every `TurnSignal` construction site in `turn.rs`.
    pub(super) fn turn_verification(
        &self,
        history: &[Message],
    ) -> Option<crate::reflect::VerificationEvidence> {
        let mutating: std::collections::HashSet<String> = self
            .tools
            .definitions()
            .into_iter()
            .filter(|d| d.mutates)
            .map(|d| d.name)
            .collect();
        crate::reflect::derive_verification_evidence(
            history,
            self.cfg.explicit_outcome_signal,
            &|name| mutating.contains(name),
        )
    }

    /// Build the pre-loop state for one turn: expand the user text,
    /// push the user message, seed provenance and assemble the budgeted
    /// learned-context suffix (see module docs of the parent `agent`
    /// module for the injection discipline).
    pub(super) async fn prepare_turn(
        &self,
        history: &mut Vec<Message>,
        user_text: String,
        extra_parts: Vec<ContentPart>,
        ctx: &ToolContext,
    ) -> TurnSetup {
        // Session context files (item 7): loaded once per
        // `(session_id, cwd)` via `spawn_blocking` and served frozen
        // afterwards — mid-session edits apply only after a new
        // session or `Agent::reload_context_files`.
        let context = self.session_context(&ctx.session_id, &ctx.cwd).await;
        let system = crate::context::effective_system_prompt(
            &self.cfg.personality,
            &self.cfg.system,
            &context,
        );
        let expanded =
            crate::context::expand_at_references(&user_text, &ctx.cwd, self.url_fetcher.as_deref())
                .await;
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
                .filter(|e| {
                    e.kind == primecortex_types::MemoryKind::Preference
                        && !crate::profile::preference_suppressed(e)
                })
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
        // -- Reflections (Wave 4 item 11: lesson rules) --
        // Reflections obey the same discipline as lessons: injected
        // only when learning is enabled (lesson-store mode allows
        // injection; `Off` = empty-store behaviour, no rows), only
        // trigger-eligible reflections ([`reflection_trigger_eligible`]
        // — verified-evidence or explicit-failure triggers), at most
        // 1 per turn ([`MAX_REFLECTIONS_PER_TURN`]), within the last
        // [`REFLECTION_INJECTION_WINDOW_TURNS`] reflections, charged
        // against the dedicated 1,200-char lesson budget (NOT the
        // shared learned pool — decided here, charged into
        // `lesson_state.rendered_chars` below so mid-turn lessons
        // plan against the remainder), and logged as injection-plan
        // rows exactly like lessons (`store` included, `store:budget`
        // dropped, `store:shadow` for newer ineligible reflections
        // skipped over). Reflections carry no store id, so the log id
        // is a synthetic content hash (stable across turns).
        let mut reflection_rows: Vec<InjectionPlanRow> = Vec::new();
        let mut reflections_block = String::new();
        let mut reflections_charged: usize = 0;
        if self.cfg.lesson_store_mode.allows_injection()
            && let Some(store) = &self.cfg.reflections
            && let Ok(recent) = store.list_reflections(
                &ctx.session_id,
                crate::reflect::REFLECTION_INJECTION_WINDOW_TURNS,
            )
        {
            let synthetic_id = |r: &crate::reflect::Reflection| {
                synthetic_injection_id(
                    "reflection",
                    &format!(
                        "{}|{}|{}|{}",
                        r.session_id,
                        r.created_at,
                        r.trigger.label(),
                        r.text
                    ),
                )
            };
            let line_chars = |r: &crate::reflect::Reflection| {
                format!("- [{}] {}\n", r.trigger.label(), r.text)
                    .chars()
                    .count()
            };
            // Newest-first: walk until the first eligible reflection
            // (the dose-1 pick); newer ineligible ones log shadow rows.
            let mut picked: Option<crate::reflect::Reflection> = None;
            for r in &recent {
                if picked.is_some() {
                    break;
                }
                if crate::reflect::reflection_trigger_eligible(&r.trigger) {
                    picked = Some(r.clone());
                } else {
                    reflection_rows.push((
                        "reflection".to_owned(),
                        synthetic_id(r),
                        i64::try_from(line_chars(r)).unwrap_or(i64::MAX),
                        crate::session_store::INJECTION_PROVENANCE_STORE_SHADOW.to_owned(),
                        false,
                    ));
                }
            }
            if let Some(r) = &picked {
                let header_chars = "\n\n## Reflections from earlier turns\n".chars().count();
                let total = header_chars + line_chars(r);
                let included = total <= LESSON_INJECTION_TURN_BUDGET_CHARS;
                reflection_rows.push((
                    "reflection".to_owned(),
                    synthetic_id(r),
                    i64::try_from(line_chars(r)).unwrap_or(i64::MAX),
                    if included {
                        crate::session_store::INJECTION_PROVENANCE_STORE.to_owned()
                    } else {
                        "store:budget".to_owned()
                    },
                    included,
                ));
                if included {
                    reflections_block = crate::reflect::render_reflections(std::slice::from_ref(r));
                    reflections_charged = reflections_block.chars().count();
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
                        ) && !crate::profile::preference_suppressed(&h.entry)
                    })
                    .take(5)
                    .collect();
                crate::agent::lessons::feedback_facts::retain_valid_hits(&mut picked_hits);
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
        let mut envfact_entries: Vec<primecortex_types::MemoryEntry> = Vec::new();
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
        {
            envfact_entries = crate::agent::lessons::feedback_facts::collect_env_facts(
                &guard,
                &ctx.cwd,
                &user_text,
                crate::agent::lessons::fact_merge::env_facts_max(),
            );
            for (item_id, chars) in
                crate::agent::lessons::feedback_facts::env_fact_candidates(&envfact_entries)
            {
                candidates.push(InjectionCandidate::store_row("envfact", item_id, chars));
            }
        }
        // T57/T61 episodes use their own dedicated `episodes_tokens`
        // budget (rendered after `MAX_LEARNED_CONTEXT_CHARS` and
        // `task_start` lessons so envfacts never starve episodes and
        // episodes never starve lessons).
        let mut episode_entries: Vec<primecortex_memory::Episode> = Vec::new();
        let mut prior_observations: Vec<primecortex_memory::Episode> = Vec::new();
        if let Some(store) = &self.cfg.profile_store
            && let Ok(guard) = store.lock()
        {
            episode_entries = crate::agent::lessons::episodes_window::retrieve_episodes_window(
                &guard,
                &ctx.cwd,
                &user_text,
                &ctx.session_id,
                self.cfg.episodes,
                self.cfg.episodes_k,
                self.cfg.episodes_recent,
                self.cfg.episodes_tokens,
                chrono::Utc::now().timestamp(),
            )
            .unwrap_or_default();
            prior_observations =
                crate::agent::lessons::episodes_window::retrieve_compact_prior_observations(
                    &guard,
                    &ctx.cwd,
                    &ctx.session_id,
                    self.cfg.episodes,
                    &episode_entries,
                    16,
                    4_800,
                )
                .unwrap_or_default();
        }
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
        // Reflections are NOT shared-pool candidates anymore (Wave 4
        // item 11): they were decided against the dedicated lesson
        // budget above and render from `reflections_block` directly.
        // Shared candidates keep the pc12 hard-budget allocation +
        // fit loop below (headers included, never over the cap).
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
            recall_block.push_str(
                &crate::agent::lessons::feedback_facts::render_chosen_env_facts(
                    &envfact_entries,
                    flags,
                    state_recall_start + state_hit_entries.len(),
                ),
            );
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
            // Wave 4 item 11: the reflection block was decided
            // against the dedicated lesson budget above (dose 1,
            // eligible triggers only) and renders verbatim — it is
            // not part of the shared-pool flags or the fit loop.
            let reflections_block = reflections_block.clone();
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
        // LEARN-7: reflection rows must reflect the FINAL assembled
        // output. `assemble_dynamic_context` truncates the tail
        // (reflections render last), so a reflection decided
        // "included" against the dedicated budget may be partial
        // or absent here: strip any partial tail whole, un-charge
        // the lesson budget, and flip its row to store:budget.
        if !reflections_block.is_empty()
            && !reflection_fully_rendered(&dynamic_context, &reflections_block)
        {
            strip_partial_block_suffix(&mut dynamic_context, &reflections_block);
            reflections_charged = 0;
            for row in reflection_rows.iter_mut() {
                if row.0 == "reflection" && row.4 {
                    row.3 = "store:budget".to_owned();
                    row.4 = false;
                }
            }
        }
        // Attribution lists follow the FINAL flags: only items that
        // actually rendered earn outcome credit at turn end (helpful
        // on verified success, harmful on failure).
        let injected_memory_ids: Vec<String> = picked_hits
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
        // Wave 4 item 11: reflection rows ride the same plan
        // (included / store:budget / store:shadow, logged per call
        // exactly like lessons).
        injection_plan.extend(reflection_rows);
        // pc16 lesson state for this turn (first-touch / on-failure
        // injections append plan rows + dynamic-suffix blocks
        // mid-turn; see `inject_lessons_for_scope`). The rendered
        // reflection (if any) pre-charges the dedicated lesson
        // budget so lessons and reflections share the 1,200 chars.
        let mut lesson_state = LessonTurnState {
            rendered_chars: reflections_charged,
            current_seq: self
                .cfg
                .profile_store
                .as_ref()
                .and_then(|s| s.lock().ok())
                .and_then(|g| g.scope_sequence(&ctx.cwd).ok()),
            ..Default::default()
        };
        let lesson_call_log: Vec<String> = Vec::new();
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
        // T32 structure point (turn start): fingerprint/subject
        // lessons ride the first request (see TurnStructure::probes).
        let structure =
            crate::agent::lessons::discovered::TurnStructure::at_turn_start(&ctx.cwd, &user_text);
        let fp_probes = structure.probes(&ctx.cwd);
        if !fp_probes.is_empty() {
            self.inject_lessons_for_scope(
                &ctx.session_id,
                &fp_probes,
                &[primecortex_memory::LessonTrigger::TaskStart],
                &ctx.cwd,
                &mut lesson_state,
                &mut dynamic_context,
                &mut injection_plan,
            );
        }
        let prior_obs_block =
            crate::agent::lessons::episodes_render::render_prior_observations(&prior_observations);
        if !prior_obs_block.is_empty() {
            dynamic_context.push_str(&prior_obs_block);
        }
        let episodes_block =
            crate::agent::lessons::episodes_render::render_episodes(&episode_entries);
        if !episodes_block.is_empty() {
            dynamic_context.push_str(&episodes_block);
            for (item_id, chars) in
                crate::agent::lessons::episodes::episode_candidates(&episode_entries)
            {
                injection_plan.push((
                    "episode".to_owned(),
                    item_id,
                    i64::try_from(chars).unwrap_or(i64::MAX),
                    crate::session_store::INJECTION_PROVENANCE_STORE.to_owned(),
                    true,
                ));
            }
        }
        self.session_start_once(&ctx.session_id).await;
        let turn_start_dynamic_len = dynamic_context.len();
        let sent_annex_offset = turn_start_dynamic_len;
        let mid_turn_annexes: Vec<(usize, String)> = Vec::new();
        let all_text = String::new();
        let tools_run: Vec<String> = Vec::new();
        // Per-turn learning signal inputs: any error tool result this
        // turn (denied/blocked/malformed/nudged/failed dispatch) and
        // a user correction opening the turn.
        let user_correction = crate::reflect::is_user_correction(&user_text);
        let turn_tool_error = false;
        // Costly-success inputs (pc12): a loop-guard NUDGE (the turn
        // may still finish cleanly) vs a genuine tool error that the
        // episode recovered from. The nudge branch below sets only
        // `loop_guard_nudged`; every other error site sets
        // `recovered_tool_error` alongside `turn_tool_error`.
        let loop_guard_nudged = false;
        let recovered_tool_error = false;
        // State retrieval, point (b) on-error: fired once, at the
        // first tool error of the turn; `turn_touched_paths` feeds
        // its query signature (paths from tool arguments seen so
        // far this turn).
        let state_on_error_done = false;
        let turn_touched_paths: Vec<String> = Vec::new();
        // Tool-effect ledger coordinates for this turn: the turn index
        // is the 1-based count of user messages in the transcript
        // (current user message included, captured once here so
        // mid-turn compaction cannot renumber in-flight effects); the
        // per-turn counter numbers mutating dispatches 0..n. Together
        // with the session id they form the deterministic effect key
        // `session:turn:index` — a post-crash retry of this same turn
        // (transcript restored to its pre-turn state) regenerates the
        // same keys and is refused instead of re-executing.
        // Effect-ledger turn coordinates (CORE-16): the counted
        // index is only a floor — with a ledger store attached the
        // persisted per-session allocation keeps numbering monotonic
        // even after compaction shrank the transcript. Allocation
        // failure falls back to the counted index (the ledger write
        // itself then still fails closed at dispatch if the store
        // is unreachable).
        let history_turn_count =
            i64::try_from(history.iter().filter(|m| m.role == Role::User).count())
                .unwrap_or(i64::MAX);
        let ledger_turn_index = match self.effect_ledger_store() {
            Some(store) => store
                .allocate_turn_index(&ctx.session_id, history_turn_count)
                .unwrap_or(history_turn_count),
            None => history_turn_count,
        };
        let ledger_call_index: i64 = 0;
        let last_call_sig: Option<(String, String)> = None;
        let repeats = 0usize;
        // Loop guard: per-turn count of identical (tool name,
        // canonical-arguments hash) calls across ALL steps/batches
        // of this turn (not only consecutive ones like `repeats`).
        let loop_counts: std::collections::HashMap<(String, u64), usize> =
            std::collections::HashMap::new();
        // Tools denied headless this turn (no approver wired): a repeat
        // call replays the same denial text without re-asking.
        let headless_denied_tools: std::collections::HashSet<String> =
            std::collections::HashSet::new();
        // Stall detection (Masterplan 2.6): progress tracker fed by
        // `finish_tool_result` for every result of every step and
        // judged at each step end. Runs AFTER the unchanged
        // identical-call loop guard (which is evaluated in Phase 1
        // of each batch, before any dispatch).
        let stall_tracker = StallTracker::new();
        // Stall shadow accounting (Opus Runde 3): would-trigger
        // facts for this turn (shadow mode only; stay `false` in
        // active mode and on every early-return path before a
        // trigger fired).
        let stall_would_nudge = false;
        let stall_would_abort = false;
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
        let usage = UsageAccounting::new();
        // Prompt-cache keepalive (Masterplan 1.3): wall time of the
        // last provider touch (turn start, then every finished model
        // stream and every keepalive). Long tool executions push the
        // next pre-call check over the threshold.
        let last_provider_touch = std::time::Instant::now();
        // Config hash frozen at turn start (Opus Runde 3): snapshot
        // hash + toolset + mode/budgets as of NOW, stamped into
        // every step fact of this turn. Under ReadWrite the store
        // may move during the turn; the trace asserts the start.
        // The toolset names come from the cached definitions built
        // below (one registry snapshot per turn, spec T7B item 8) —
        // identical input to `Agent::config_hash` at this instant.
        // Smart browser prefetch (W5 T31): a user turn containing
        // an http(s) URL activates the browser family now, so the
        // first request already advertises e.g. `browser.open`
        // and no model step is spent on `tool_search` first. Turns
        // without a URL activate nothing (zero-leak deferral kept).
        if self.cfg.profile == HarnessProfile::Smart
            && let Some(store) = self
                .tools
                .get("tool_search")
                .and_then(|t| t.deferred_store())
        {
            primecortex_tools::smart_prefetch_browser_if_url(&turn_user_text, &store);
        }
        let mut defs = self.tools.definitions();
        if paging_budget.is_some() {
            defs.extend(crate::paging::page_tool_definitions());
        }
        let tool_defs = Arc::new(defs);
        let store_snapshot_hash = self
            .cfg
            .lesson_store_snapshot_hash()
            .unwrap_or_else(|| primecortex_memory::lessons::lesson_store_snapshot_hash(&[]));
        let tool_names: Vec<String> = tool_defs.iter().map(|d| d.name.clone()).collect();
        let turn_config_hash = self.cfg.config_hash_for(
            &tool_names,
            &store_snapshot_hash,
            self.cache_keepalive_enabled,
            verify_filter_enabled_from_env(),
        );
        TurnSetup {
            system,
            turn_user_text,
            provenance,
            dynamic_context,
            injected_memory_ids,
            active_playbook_ids,
            injection_plan,
            lesson_state,
            lesson_call_log,
            turn_start_dynamic_len,
            sent_annex_offset,
            mid_turn_annexes,
            all_text,
            tools_run,
            user_correction,
            turn_tool_error,
            loop_guard_nudged,
            recovered_tool_error,
            state_on_error_done,
            turn_touched_paths,
            ledger_turn_index,
            ledger_call_index,
            last_call_sig,
            repeats,
            loop_counts,
            headless_denied_tools,
            stall_tracker,
            stall_would_nudge,
            stall_would_abort,
            paging_budget,
            usage,
            last_provider_touch,
            turn_config_hash,
            tool_defs,
            structure,
        }
    }
}
