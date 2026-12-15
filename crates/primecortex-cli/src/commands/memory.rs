//! `memory` subcommand plus `reflect` (episodic reflection buffer) and
//! `playbook` (ACE evolving playbook) over the memory store.

use super::*;

pub(crate) fn kind_label(kind: MemoryKind) -> &'static str {
    match kind {
        MemoryKind::Fact => "fact",
        MemoryKind::Preference => "preference",
        MemoryKind::Lesson => "lesson",
        MemoryKind::Procedure => "procedure",
        MemoryKind::Insight => "insight",
    }
}

pub(crate) fn parse_kind(text: &str) -> anyhow::Result<MemoryKind> {
    match text.to_lowercase().as_str() {
        "fact" => Ok(MemoryKind::Fact),
        "preference" => Ok(MemoryKind::Preference),
        "lesson" => Ok(MemoryKind::Lesson),
        "procedure" => Ok(MemoryKind::Procedure),
        "insight" => Ok(MemoryKind::Insight),
        other => Err(anyhow::anyhow!(
            "unknown memory kind {other:?} (expected fact|preference|lesson|procedure)"
        )),
    }
}

pub(crate) async fn cmd_memory_async(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_memory_store(&dir)?;
    let now = chrono::Utc::now().timestamp();

    match sub {
        "recall" => {
            let query = flags.positional.join(" ");
            let limit = flags.limit.unwrap_or(10);
            let mut q = primecortex_memory::RecallQuery::at(query.clone(), now);
            if flags.vector {
                // Vector recall: embed the query and mix cosine in.
                // Without a configured embedder this stays pure FTS
                // (honest note on stderr, same results as before).
                match primecortex_provider::embeddings::OpenAiEmbedder::from_env() {
                    Some(embedder) => {
                        let text = query.clone();
                        match primecortex_provider::embeddings::Embedder::embed(
                            embedder.as_ref(),
                            &text,
                        )
                        .await
                        {
                            Ok(vector) => {
                                q = q.with_query_vector(vector);
                                q.weights.vector = 0.5;
                            }
                            Err(e) => {
                                eprintln!(
                                    "warning: embedding failed ({e}); falling back to FTS recall"
                                );
                            }
                        }
                    }
                    None => {
                        eprintln!(
                            "warning: --vector set but no embedder configured (set PRIMECORTEX_EMBEDDER=fake or PRIMECORTEX_API_KEY); FTS recall only"
                        );
                    }
                }
            }
            let scored = store
                .recall_scored(&q, limit)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if scored.is_empty() {
                println!("no memories match {query:?}");
                return Ok(());
            }
            for hit in &scored {
                println!(
                    "[{:.2}] {} {} (conf {:.2}): {}",
                    hit.score.total,
                    hit.entry.id,
                    kind_label(hit.entry.kind),
                    hit.entry.confidence,
                    hit.entry.text
                );
            }
            Ok(())
        }
        "add" => {
            // Usage: memory add [--kind fact|preference|lesson|procedure] "<text>"
            // (--kind may appear before or after the text; parse_flags
            // already extracted it into flags.kind.)
            let kind = match &flags.kind {
                Some(k) => parse_kind(k)?,
                None => MemoryKind::Fact,
            };
            let text = flags.positional.join(" ");
            if text.trim().is_empty() {
                eprintln!(
                    "usage: primecortex memory add [--kind fact|preference|lesson|procedure] \"<text>\""
                );
                std::process::exit(2);
            }
            let entry = MemoryEntry::new(kind, text.trim().to_owned());
            let id = store.upsert(&entry).map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("stored {id} ({})", kind_label(kind));
            Ok(())
        }
        "lessons" => {
            // Explicit retention consumer (T9/E5): `memory lessons
            // --force` runs the lesson retention rules (negative
            // attribution after >=10 injections, or 90d unused) and
            // reports how many lessons were deleted. Plain listing
            // stays read-only.
            if flags.force {
                match store.prune_lessons() {
                    Ok(removed) => println!("pruned {removed} lesson(s)"),
                    Err(e) => println!("prune failed: {e}"),
                }
            }
            // ExpeL insights first (kind=insight, with importance count),
            // then lesson-kind entries. Both are "lessons" for the user;
            // the insight count is the ExpeL importance signal.
            let insights_q = primecortex_memory::RecallQuery::at("", now);
            let insights = store
                .recall_scored(&insights_q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .into_iter()
                .filter(|h| h.entry.kind == MemoryKind::Insight)
                .collect::<Vec<_>>();
            if !insights.is_empty() {
                println!("insights (expeL):");
                for hit in &insights {
                    println!(
                        "{} [count={}] {}",
                        hit.entry.id,
                        hit.entry.insight_count.unwrap_or(0),
                        hit.entry.text
                    );
                }
            }
            // All lesson-kind entries, newest first (empty query = recent).
            let q = primecortex_memory::RecallQuery::at("", now);
            let scored = store
                .recall_scored(&q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let lessons: Vec<_> = scored
                .iter()
                .filter(|h| h.entry.kind == MemoryKind::Lesson)
                .collect();
            if lessons.is_empty() {
                println!("no lessons stored yet");
                return Ok(());
            }
            for hit in lessons {
                println!("{}: {}", hit.entry.id, hit.entry.text);
            }
            Ok(())
        }
        "list" => {
            let q = primecortex_memory::RecallQuery::at("", now);
            let scored = store
                .recall_scored(&q, flags.limit.unwrap_or(20).min(100))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if scored.is_empty() {
                println!("memory is empty");
                return Ok(());
            }
            for hit in &scored {
                println!(
                    "{} {} (conf {:.2}): {}",
                    hit.entry.id,
                    kind_label(hit.entry.kind),
                    hit.entry.confidence,
                    hit.entry.text
                );
            }
            Ok(())
        }
        "link" => {
            // `memory link <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id> [--weight W]`
            let pos = &flags.positional;
            if pos.len() < 3 {
                eprintln!(
                    "usage: primecortex memory link <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id> [--weight W]"
                );
                std::process::exit(2);
            }
            let relation = primecortex_memory::RelationKind::from_str_lossy(&pos[1]);
            let weight = flags.score.unwrap_or(1.0);
            store
                .add_relation(&pos[0], relation, &pos[2], weight)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "linked {} -[{}]-> {} (weight {weight})",
                pos[0],
                relation.as_str(),
                pos[2]
            );
            Ok(())
        }
        "unlink" => {
            // `memory unlink <from-id> <relation> <to-id>`
            let pos = &flags.positional;
            if pos.len() < 3 {
                eprintln!(
                    "usage: primecortex memory unlink <from-id> <supports|contradicts|supersedes|derived_from|extends> <to-id>"
                );
                std::process::exit(2);
            }
            let relation = primecortex_memory::RelationKind::from_str_lossy(&pos[1]);
            let removed = store
                .remove_relation(&pos[0], relation, &pos[2])
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "{} {} -[{}]-> {}",
                if removed { "unlinked" } else { "no such edge:" },
                pos[0],
                relation.as_str(),
                pos[2]
            );
            Ok(())
        }
        "edges" => {
            // `memory edges <id>` — outgoing + incoming edges of one entry.
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex memory edges <id>");
                std::process::exit(2);
            };
            let outgoing = store.relations_of(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            let incoming = store.relations_to(id).map_err(|e| anyhow::anyhow!("{e}"))?;
            if outgoing.is_empty() && incoming.is_empty() {
                println!("no edges for {id}");
                return Ok(());
            }
            for r in &outgoing {
                println!(
                    "{} -[{} w={:.2}]-> {}",
                    r.entry_id,
                    r.relation.as_str(),
                    r.weight,
                    r.target_id
                );
            }
            for r in &incoming {
                println!(
                    "{} -[{} w={:.2}]-> {}",
                    r.entry_id,
                    r.relation.as_str(),
                    r.weight,
                    r.target_id
                );
            }
            Ok(())
        }
        "embed" => {
            // `memory embed`: backfill missing vectors with the
            // configured embedder (PRIMECORTEX_EMBEDDER=fake offline,
            // else OpenAI-compatible via env). No embedder = honest error.
            let Some(embedder) = primecortex_provider::embeddings::OpenAiEmbedder::from_env()
            else {
                eprintln!(
                    "no embedder configured (set PRIMECORTEX_EMBEDDER=fake for offline, or PRIMECORTEX_API_KEY for the OpenAI-compatible endpoint)"
                );
                std::process::exit(2);
            };
            let done = store
                .backfill_embeddings(embedder.as_ref())
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("embedded {done} entries (embedder={})", embedder.slug());
            Ok(())
        }
        "reflect" => {
            // `memory reflect [--force]` — Generative-Agents periodic
            // reflection: when the importance sum over the newest
            // entries crosses the threshold (or --force), the
            // reflector writes a reflection citing evidence ids.
            let force = flags.force || flags.positional.iter().any(|a| a == "--force");
            let window = flags.limit.unwrap_or(12);
            let recent = store
                .recent_entries(window)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let due = primecortex_core::reflection_due(
                &recent,
                window,
                primecortex_core::REFLECTION_IMPORTANCE_THRESHOLD,
            );
            if due.is_none() && !force {
                let sum = primecortex_core::importance_sum_recent(&recent, window);
                println!(
                    "no reflection due (importance sum {sum} over {window} newest < threshold {}); use --force to reflect anyway",
                    primecortex_core::REFLECTION_IMPORTANCE_THRESHOLD
                );
                return Ok(());
            }
            let (trigger, sum, win) = match due {
                Some((s, w)) => (
                    primecortex_core::ReflectionTrigger::ImportanceSum { sum: s, window: w },
                    s,
                    w,
                ),
                None => (
                    primecortex_core::ReflectionTrigger::Manual,
                    primecortex_core::importance_sum_recent(&recent, window),
                    window.min(recent.len()),
                ),
            };
            let provider = pick_provider_for_review(&flags);
            if provider.slug() == "fake" {
                println!("no reviewer configured (fake provider): nothing reflected or persisted");
                return Ok(());
            }
            let reflector = primecortex_core::Reflector::new(provider);
            let sessions = primecortex_core::SessionStore::open(dir.join(SESSION_DB_NAME))
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            let reflection = reflector
                .reflect_on_memories(&sessions, &store, "memory-reflect", trigger, win)
                .await
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match reflection {
                Some(r) => {
                    println!(
                        "reflection written (sum={sum}, window={win}, evidence={}): {}",
                        r.evidence_ids.len(),
                        r.text
                    );
                    Ok(())
                }
                None => {
                    println!("memory is empty; nothing to reflect on");
                    Ok(())
                }
            }
        }
        "insight" => {
            // `memory insight <add|edit|upvote|downvote> <id?> "<text>"`
            let pos = &flags.positional;
            let op_name = pos.first().map(String::as_str).unwrap_or("");
            let text = pos.get(2).cloned().unwrap_or_default();
            let id = pos.get(1).cloned();
            let op = match op_name {
                "add" => primecortex_memory::InsightOp::Add {
                    text: pos.get(1).cloned().unwrap_or_default(),
                },
                "edit" => primecortex_memory::InsightOp::Edit { text },
                "upvote" => primecortex_memory::InsightOp::Upvote,
                "downvote" => primecortex_memory::InsightOp::Downvote,
                other => {
                    eprintln!(
                        "usage: primecortex memory insight add \"<text>\"|edit <id> \"<text>\"|upvote <id>|downvote <id> (got {other:?})"
                    );
                    std::process::exit(2);
                }
            };
            let result = primecortex_memory::apply_insight_op(&store, id.as_deref(), op)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            match result {
                Some(kept) => {
                    println!("insight {kept} updated");
                    Ok(())
                }
                None => {
                    println!("insight deleted (count reached 0)");
                    Ok(())
                }
            }
        }
        other => {
            eprintln!(
                "unknown memory subcommand: {other}\nusage: primecortex memory recall \"<query>\" [--limit N] [--vector]|add [--kind …] \"<text>\"|lessons|list|embed|link <from> <relation> <to>|unlink <from> <relation> <to>|edges <id>"
            );
            std::process::exit(2);
        }
    }
}

/// `primecortex reflect list [--session ID] | show <n>`
/// Episodic reflection buffer (Reflexion). `list` shows newest first;
/// `show <n>` prints reflection n (0 = newest) in full with evidence.
pub(crate) async fn cmd_reflect(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_session_store(&dir)?;
    let session_id = flags
        .session
        .clone()
        .or_else(|| flags.positional.first().filter(|_| sub == "list").cloned())
        .unwrap_or_default();
    let limit = flags.limit.unwrap_or(20).min(100);
    let reflections = store
        .list_reflections(&session_id, limit)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    match sub {
        "list" => {
            if reflections.is_empty() {
                println!("no reflections stored");
                return Ok(());
            }
            for (i, r) in reflections.iter().enumerate() {
                println!(
                    "[{i}] {} trigger={} evidence={} @{}: {}",
                    r.session_id,
                    r.trigger.label(),
                    r.evidence_ids.len(),
                    r.created_at,
                    r.text.chars().take(160).collect::<String>()
                );
            }
            Ok(())
        }
        "show" => {
            let n: usize = flags
                .positional
                .first()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let Some(r) = reflections.get(n) else {
                eprintln!(
                    "reflection index {n} out of range ({} stored)",
                    reflections.len()
                );
                std::process::exit(2);
            };
            println!("session: {}", r.session_id);
            println!("trigger: {}", r.trigger.label());
            if !r.evidence_ids.is_empty() {
                println!("evidence: {}", r.evidence_ids.join(", "));
            }
            println!("created_at: {}", r.created_at);
            println!("\n{}", r.text);
            Ok(())
        }
        other => {
            eprintln!("usage: primecortex reflect list [--session ID]|show <n> (got {other:?})");
            std::process::exit(2);
        }
    }
}

/// `primecortex playbook list | show <id> | prune | curate`
/// ACE evolving playbook over the memory store (tagged lessons).
pub(crate) async fn cmd_playbook(args: &[String]) -> anyhow::Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("list");
    let rest: &[String] = if args.is_empty() { &[] } else { &args[1..] };
    let flags = parse_flags(rest)?;
    let dir = data_dir(&flags);
    let store = open_memory_store(&dir)?;
    match sub {
        "list" => {
            let entries =
                primecortex_memory::load_playbook(&store).map_err(|e| anyhow::anyhow!("{e}"))?;
            if entries.is_empty() {
                println!("playbook is empty (no playbook-tagged lessons)");
                return Ok(());
            }
            for e in &entries {
                println!(
                    "{} [{}] {} (helpful={} harmful={} updated={})",
                    e.id, e.heading, e.bullet, e.helpful, e.harmful, e.updated_at
                );
            }
            Ok(())
        }
        "show" => {
            let Some(id) = flags.positional.first() else {
                eprintln!("usage: primecortex playbook show <id>");
                std::process::exit(2);
            };
            let entry = store
                .get(id)
                .map_err(|e| anyhow::anyhow!("{e}"))?
                .ok_or_else(|| anyhow::anyhow!("memory entry not found: {id}"))?;
            println!("id: {}", entry.id);
            println!("kind: {}", kind_label(entry.kind));
            println!("tags: {}", entry.tags.join(", "));
            println!("confidence: {:.2}", entry.confidence);
            println!("\n{}", entry.text);
            Ok(())
        }
        "prune" => {
            // Grow-and-refine: dedupe + prune harmful>=2 / harmful>helpful.
            let entries =
                primecortex_memory::load_playbook(&store).map_err(|e| anyhow::anyhow!("{e}"))?;
            let (kept, removed) = primecortex_memory::prune_playbook(&entries);
            let kept_count = primecortex_memory::persist_playbook(&store, &kept)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "playbook refined: kept {kept_count} entries, removed {removed} (duplicates merged / harmful pruned)"
            );
            Ok(())
        }
        "curate" => {
            // ACE Curator cycle: merge fresh lessons as a delta,
            // grow-and-refine prune when over threshold — the SAME
            // path the agent runs post-turn when the playbook
            // reports needs_refine (reflect_after_turn), triggered
            // manually here with store-lesson candidates.
            //
            // Distillation fills the playbook: when a REAL reviewer
            // provider is configured, `distill_lessons` asks it to
            // draft bullets from the fresh lessons (real LLM
            // distillation). Without one (fake/unconfigured), the
            // deterministic path merges the store lessons directly
            // — and says so. (The post-turn agent auto-loop stays
            // deterministic; this is the manual CLI enrichment.)
            let stored = playbook_lesson_candidates(&store)?;
            let reviewer = pick_provider_for_review(&flags);
            let (candidates, how) = if reviewer.slug() != "fake" && !stored.is_empty() {
                let tail = stored
                    .iter()
                    .map(|e| format!("{}: {}", e.heading, e.bullet))
                    .collect::<Vec<_>>()
                    .join("\n");
                let distilled = primecortex_memory::distill_lessons(
                    &tail,
                    "manual playbook curate (fresh lessons)",
                    Some(&reviewer),
                )
                .await;
                let is_template_fallback = distilled.len() == 1
                    && distilled[0].heading == "Lessons"
                    && distilled[0].bullet.starts_with("Outcome was");
                if is_template_fallback {
                    (
                        stored,
                        "reviewer distillation unavailable/empty — deterministic store-lesson merge"
                            .to_owned(),
                    )
                } else {
                    (
                        distilled,
                        "reviewer-provider LLM distillation (distill_lessons)".to_owned(),
                    )
                }
            } else {
                (
                    stored,
                    "deterministic store-lesson merge (no real reviewer provider configured)"
                        .to_owned(),
                )
            };
            println!("[playbook] curate via {how}");
            let (kept, added, merged, pruned) =
                primecortex_memory::curator_cycle(&store, &candidates)
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!(
                "playbook curate: kept {kept} entries, added {added}, merged {merged}, pruned {pruned}"
            );
            Ok(())
        }
        other => {
            eprintln!("usage: primecortex playbook list|show <id>|prune|curate (got {other:?})");
            std::process::exit(2);
        }
    }
}

/// Fresh-lesson candidates for `playbook curate`: recent `Lesson`
/// memory entries that are not playbook-tagged yet (capped,
/// newest-first recall order). The Curator decides via delta
/// merge (dedupe/contradiction) what actually lands — this only
/// proposes.
pub(crate) fn playbook_lesson_candidates(
    store: &primecortex_memory::MemoryStore,
) -> anyhow::Result<Vec<primecortex_memory::PlaybookEntry>> {
    let recent = store.recall("", 50).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(recent
        .into_iter()
        .filter(|e| {
            e.kind == MemoryKind::Lesson
                && !e
                    .tags
                    .iter()
                    .any(|t| t == primecortex_memory::playbook::PLAYBOOK_TAG)
        })
        .take(10)
        .map(|e| primecortex_memory::PlaybookEntry {
            id: String::new(),
            heading: "Lessons".to_owned(),
            bullet: e.text.chars().take(300).collect(),
            helpful: 0,
            harmful: 0,
            updated_at: e.last_used_at,
        })
        .collect())
}
